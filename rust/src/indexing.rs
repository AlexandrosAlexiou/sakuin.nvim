//! Index build/update jobs.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;

use parking_lot::{Mutex, RwLock};
use rayon::prelude::*;
use tantivy::schema::Schema;
use tantivy::{IndexReader, IndexWriter};

use crate::index;
use crate::state::snapshot;
use crate::walker;

/// Thread count for the I/O-bound phases (directory walk, file reads). These
/// phases spend their time blocked in `open()`.
pub(crate) fn io_parallelism() -> usize {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    (cores * 4).clamp(16, 64)
}

/// Set to true by shutdown() to ask any in-flight index build/update to stop
/// and commit whatever progress it has made so far.
static CANCEL_INDEXING: AtomicBool = AtomicBool::new(false);

static INDEXING_THREADS: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());

/// Held for a whole build, sync or watcher batch. Each of them deletes a path
/// and then re-adds it, and a delete only reaches documents added before it,
/// so two jobs at once would both add the same file.
static INDEX_JOB: Mutex<()> = Mutex::new(());

pub(crate) fn track_thread(handle: JoinHandle<()>) {
    let mut threads = INDEXING_THREADS.lock();
    threads.retain(|h| !h.is_finished());
    threads.push(handle);
}

pub(crate) fn is_cancelled() -> bool {
    CANCEL_INDEXING.load(Ordering::Relaxed)
}

/// Make in-flight builds/updates stop early, commit what they have, and exit.
/// The flag is only cleared once they're gone, so a job that hasn't reached
/// its loop yet can't miss it.
pub(crate) fn cancel_and_join() {
    CANCEL_INDEXING.store(true, Ordering::SeqCst);
    let threads = std::mem::take(&mut *INDEXING_THREADS.lock());
    for handle in threads {
        let _ = handle.join();
    }
    CANCEL_INDEXING.store(false, Ordering::SeqCst);
}

pub(crate) fn commit_and_reload(
    writer: &RwLock<IndexWriter>,
    reader: &IndexReader,
) -> Result<(), String> {
    writer
        .write()
        .commit()
        .map_err(|e| format!("Failed to commit: {}", e))?;
    if let Err(e) = reader.reload() {
        log::warn!("Reader reload after commit failed: {}", e);
    }
    Ok(())
}

/// Shared rayon indexing loop. Reads each file, adds the doc under a shared
/// read lock (add_document only needs &self), and bails on CANCEL_INDEXING.
/// `on_indexed(is_update)` is called for each success so callers can split
/// add/update counters.
fn run_index_job<F>(
    project_root: &std::path::Path,
    schema: &Schema,
    writer: &RwLock<IndexWriter>,
    files: &[(PathBuf, u64, bool)],
    on_indexed: F,
) where
    F: Fn(bool) + Sync,
{
    // Dedicated oversubscribed pool: the work here is dominated by blocking
    // file reads, not CPU (see `io_parallelism`).
    let job = || index_files(project_root, schema, writer, files, &on_indexed);
    match rayon::ThreadPoolBuilder::new()
        .num_threads(io_parallelism())
        .thread_name(|i| format!("sakuin-read-{i}"))
        .build()
    {
        Ok(pool) => pool.install(job),
        Err(e) => {
            log::warn!("Failed to build read pool ({}), using global rayon pool", e);
            job()
        }
    }
}

fn index_files<F>(
    project_root: &std::path::Path,
    schema: &Schema,
    writer: &RwLock<IndexWriter>,
    files: &[(PathBuf, u64, bool)],
    on_indexed: &F,
) where
    F: Fn(bool) + Sync,
{
    files
        .par_iter()
        .for_each(|(file_path, modified, is_update)| {
            if is_cancelled() {
                return;
            }
            match index::prepare_doc(project_root, file_path, *modified) {
                Ok(None) => {}
                Ok(Some(doc)) => {
                    let w = writer.read();
                    match index::add_prepared_doc(&w, schema, doc) {
                        Ok(()) => on_indexed(*is_update),
                        Err(e) => log::warn!("Failed to index {:?}: {}", file_path, e),
                    }
                }
                Err(e) => log::warn!("Failed to read {:?}: {}", file_path, e),
            }
        });
}

/// Rayon tasks read files and call add_document directly. Adds only need
/// &IndexWriter, so they proceed concurrently under the read lock; the write
/// lock is taken only to commit.
pub fn build_index() -> Result<u64, String> {
    let _job = INDEX_JOB.lock();
    let s = snapshot()?;

    let files = walker::walk_project(&s.project_root, &s.config);
    // A cancelled walk stops early; clearing the index for it would wipe it.
    if is_cancelled() {
        return Ok(0);
    }

    s.writer
        .read()
        .delete_all_documents()
        .map_err(|e| format!("Failed to clear index: {}", e))?;

    let indexed = AtomicU64::new(0);
    let files: Vec<(PathBuf, u64, bool)> = files.into_iter().map(|(p, m)| (p, m, false)).collect();
    run_index_job(&s.project_root, &s.schema, &s.writer, &files, |_| {
        indexed.fetch_add(1, Ordering::Relaxed);
    });

    commit_and_reload(&s.writer, &s.reader)?;

    let indexed = indexed.load(Ordering::Relaxed);
    log::info!("Full index build complete: {} files indexed", indexed);
    Ok(indexed)
}

pub fn update_index() -> Result<(u64, u64, u64), String> {
    let _job = INDEX_JOB.lock();
    let s = snapshot()?;
    let files_on_disk = walker::walk_project(&s.project_root, &s.config);
    // A cancelled walk stops early; the files it never reached are not deleted.
    if is_cancelled() {
        return Ok((0, 0, 0));
    }

    let indexed_mtimes = index::all_indexed_mtimes(&s.reader, &s.schema);

    let disk_set: HashSet<String> = files_on_disk
        .iter()
        .filter_map(|(p, _)| index::rel_path(&s.project_root, p).ok())
        .collect();

    let mut removed: u64 = 0;
    {
        let w = s.writer.read();
        for indexed_path in indexed_mtimes.keys() {
            if !disk_set.contains(indexed_path) {
                index::delete_by_path(&w, &s.schema, indexed_path);
                removed += 1;
            }
        }
    }

    let files_to_index: Vec<(PathBuf, u64, bool)> = files_on_disk
        .into_iter()
        .filter_map(|(file_path, disk_mtime)| {
            let rel = index::rel_path(&s.project_root, &file_path).ok()?;
            match indexed_mtimes.get(&rel) {
                None => Some((file_path, disk_mtime, false)),
                Some(&stored) if disk_mtime != stored => Some((file_path, disk_mtime, true)),
                _ => None,
            }
        })
        .collect();

    {
        let w = s.writer.read();
        for (path, _, is_update) in &files_to_index {
            if *is_update {
                index::delete_by_path(&w, &s.schema, &index::rel_path(&s.project_root, path)?);
            }
        }
    }

    let added = AtomicU64::new(0);
    let updated = AtomicU64::new(0);
    run_index_job(
        &s.project_root,
        &s.schema,
        &s.writer,
        &files_to_index,
        |is_update| {
            if is_update {
                updated.fetch_add(1, Ordering::Relaxed);
            } else {
                added.fetch_add(1, Ordering::Relaxed);
            }
        },
    );

    commit_and_reload(&s.writer, &s.reader)?;

    let added = added.load(Ordering::Relaxed);
    let updated = updated.load(Ordering::Relaxed);
    log::info!(
        "Incremental update: +{} added, ~{} updated, -{} removed",
        added,
        updated,
        removed
    );
    Ok((added, updated, removed))
}

/// Narrows a git diff to what the index still has wrong. On a branch switch
/// the file events usually arrive first and index the same files, so most of
/// the diff is already up to date by the time the HEAD change is seen.
pub(crate) fn drop_already_synced(modified: &mut Vec<PathBuf>, deleted: &mut Vec<PathBuf>) {
    let Ok(s) = snapshot() else {
        return;
    };
    let searcher = s.reader.searcher();
    let stored = |path: &PathBuf| {
        let rel = index::rel_path(&s.project_root, path).ok()?;
        index::indexed_mtime(&searcher, &s.schema, &rel)
    };
    modified.retain(|path| {
        let on_disk = std::fs::metadata(path)
            .ok()
            .map(|md| index::mtime_nanos(&md));
        on_disk.is_none() || on_disk != stored(path)
    });
    deleted.retain(|path| stored(path).is_some());
}

pub fn batch_update_files(to_remove: &[PathBuf], to_reindex: &[PathBuf]) -> Result<(), String> {
    let _job = INDEX_JOB.lock();
    // Snapshot, not the global lock: a branch switch can touch thousands of
    // files, and search_submit takes that lock on every keystroke.
    let s = snapshot()?;
    let filter = crate::path_filter::PathFilter::new(&s.project_root, &s.config);
    let writer = s.writer.read();
    let searcher = s.reader.searcher();
    let mut changed = false;

    // Delete everything indexed before the indexable check, so a file that
    // became ignored, binary or too large is evicted instead of staying
    // searchable. Paths the index never held are left alone: a build tool
    // writing into an ignored folder would otherwise cause a commit per batch.
    for path in to_remove.iter().chain(to_reindex) {
        match index::rel_path(&s.project_root, path) {
            Ok(rel) => {
                if index::indexed_mtime(&searcher, &s.schema, &rel).is_some() {
                    index::delete_by_path(&writer, &s.schema, &rel);
                    changed = true;
                }
            }
            Err(e) => log::warn!("Watcher: {}", e),
        }
    }

    for path in to_reindex {
        if !filter.is_indexable(path) {
            log::debug!("Watcher: skipping non-indexable {:?}", path);
            continue;
        }
        match index::index_file(&writer, &s.schema, &s.project_root, path) {
            Ok(added) => {
                changed |= added;
                log::debug!("Watcher: reindexed {:?}", path);
            }
            Err(e) => log::warn!("Watcher: failed to reindex {:?}: {}", path, e),
        }
    }

    if changed {
        drop(writer);
        commit_and_reload(&s.writer, &s.reader)?;
    }

    Ok(())
}
