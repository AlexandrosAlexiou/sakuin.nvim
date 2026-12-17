use std::fs;
use std::path::Path;

use tantivy::collector::DocSetCollector;
use tantivy::directory::MmapDirectory;
use tantivy::query::TermQuery;
use tantivy::schema::*;
use tantivy::tokenizer::TextAnalyzer;
use tantivy::{doc, Index, IndexReader, IndexWriter, ReloadPolicy, Searcher, TantivyDocument};

use crate::binary_detect::{binary_by_extension, looks_binary};
use crate::tokenizer::{TrigramTokenizer, TRIGRAM_TOKENIZER_NAME};
use crate::types::IndexStats;

pub const FIELD_PATH: &str = "path";
pub const FIELD_PATH_EXACT: &str = "path_exact";
pub const FIELD_BODY: &str = "body";
pub const FIELD_MODIFIED: &str = "modified";

pub fn build_schema() -> Schema {
    let mut builder = Schema::builder();

    // Basic (doc ids only): search collects candidate docs and verifies them
    // with a line scan, so trigram frequencies and positions are never read.
    // Dropping them shrinks postings and speeds up indexing and merging.
    let trigram_indexing = TextFieldIndexing::default()
        .set_tokenizer(TRIGRAM_TOKENIZER_NAME)
        .set_index_option(IndexRecordOption::Basic);
    let trigram_text_stored = TextOptions::default()
        .set_indexing_options(trigram_indexing.clone())
        .set_stored();
    let trigram_text = TextOptions::default().set_indexing_options(trigram_indexing);

    builder.add_text_field(FIELD_PATH, trigram_text_stored);

    // Exact (untokenized) copy of the path, used for delete-by-path and
    // mtime lookups. STRING = exact match, STORED so we can read it back.
    builder.add_text_field(FIELD_PATH_EXACT, STRING | STORED);

    // Body is not stored (too large).
    builder.add_text_field(FIELD_BODY, trigram_text);

    // Nanoseconds since the epoch, read back from the doc store by update_index.
    builder.add_u64_field(FIELD_MODIFIED, STORED);

    builder.build()
}

// Bump when schema/tokenizer changes; mismatches trigger a full index wipe+rebuild.
const SCHEMA_VERSION: &str = "v6";

pub fn open_or_create_index(index_dir: &Path) -> Result<Index, String> {
    let index_path = index_dir.join("index");
    let version_marker = index_dir.join("schema.ver");

    if index_path.exists() {
        let stored = fs::read_to_string(&version_marker).unwrap_or_default();
        if stored.trim() != SCHEMA_VERSION {
            log::info!(
                "Schema version mismatch (stored={:?}, current={}): wiping index for rebuild",
                stored.trim(),
                SCHEMA_VERSION
            );
            fs::remove_dir_all(&index_path)
                .map_err(|e| format!("Failed to remove stale index {:?}: {}", index_path, e))?;
        }
    }

    fs::create_dir_all(&index_path)
        .map_err(|e| format!("Failed to create index directory {:?}: {}", index_path, e))?;

    let schema = build_schema();
    let dir = MmapDirectory::open(&index_path)
        .map_err(|e| format!("Failed to open MmapDirectory {:?}: {}", index_path, e))?;

    let index = Index::open_or_create(dir, schema)
        .map_err(|e| format!("Failed to open or create index: {}", e))?;

    let trigram_analyzer = TextAnalyzer::builder(TrigramTokenizer::default()).build();
    index
        .tokenizers()
        .register(TRIGRAM_TOKENIZER_NAME, trigram_analyzer);

    fs::write(&version_marker, SCHEMA_VERSION)
        .map_err(|e| format!("Failed to write schema version marker: {}", e))?;

    Ok(index)
}

/// Arena budget per indexing thread. Tantivy flushes a segment whenever a
/// thread's arena fills, and the trigram tokenizer emits one token per
/// character, so a small arena means thousands of tiny segments on a large
/// repo and constant merging. The arena grows on demand, so this is a cap on
/// peak usage during a build, not a steady-state allocation.
const WRITER_HEAP_PER_THREAD: usize = 256 * 1024 * 1024;

/// Mirrors tantivy's own cap on indexing threads.
const WRITER_MAX_THREADS: usize = 8;

pub fn create_writer(index: &Index) -> Result<IndexWriter, String> {
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(WRITER_MAX_THREADS);
    index
        .writer_with_num_threads(threads, threads * WRITER_HEAP_PER_THREAD)
        .map_err(|e| match e {
            // The lock is an OS flock, so it's only held by a live process.
            tantivy::TantivyError::LockFailure(..) => {
                "Index is in use by another sakuin instance (Neovim or CLI)".to_string()
            }
            e => format!("Failed to create IndexWriter: {}", e),
        })
}

pub fn create_reader(index: &Index) -> Result<IndexReader, String> {
    index
        .reader_builder()
        .reload_policy(ReloadPolicy::OnCommitWithDelay)
        .try_into()
        .map_err(|e| format!("Failed to create IndexReader: {}", e))
}

// A pre-read document. Split from `add_prepared_doc` so the CPU/IO-heavy read
// can run in parallel (Rayon) while the writer is touched only briefly.
pub struct PreparedDoc {
    pub relative: String,
    pub body: String,
    pub modified: u64,
}

pub fn rel_path(project_root: &Path, path: &Path) -> Result<String, String> {
    path.strip_prefix(project_root)
        .map(|r| r.to_string_lossy().into_owned())
        .map_err(|_| format!("{:?} is outside project root {:?}", path, project_root))
}

/// Nanosecond precision, so an edit within the same second as the last
/// index still registers as a change.
pub fn mtime_nanos(metadata: &fs::Metadata) -> u64 {
    metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

/// `modified` comes from the walker's stat so the file isn't stat'ed twice.
/// Returns `None` for a file whose content turns out to be binary.
pub fn prepare_doc(
    project_root: &Path,
    file_path: &Path,
    modified: u64,
) -> Result<Option<PreparedDoc>, String> {
    let relative = rel_path(project_root, file_path)?;
    let bytes =
        fs::read(file_path).map_err(|e| format!("Failed to read {:?}: {}", file_path, e))?;
    if binary_by_extension(file_path).is_none() && looks_binary(&bytes) {
        return Ok(None);
    }
    // Valid UTF-8 (the common case) is moved, not copied.
    let body = String::from_utf8(bytes)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());

    Ok(Some(PreparedDoc {
        relative,
        body,
        modified,
    }))
}

pub fn add_prepared_doc(
    writer: &IndexWriter,
    schema: &Schema,
    doc: PreparedDoc,
) -> Result<(), String> {
    let path_field = schema.get_field(FIELD_PATH).unwrap();
    let path_exact_field = schema.get_field(FIELD_PATH_EXACT).unwrap();
    let body_field = schema.get_field(FIELD_BODY).unwrap();
    let modified_field = schema.get_field(FIELD_MODIFIED).unwrap();

    writer
        .add_document(doc!(
            path_field => doc.relative.clone(),
            path_exact_field => doc.relative,
            body_field => doc.body,
            modified_field => doc.modified,
        ))
        .map_err(|e| format!("Failed to add document: {}", e))?;

    Ok(())
}

/// Caller must delete any existing document for this path before calling.
/// Returns whether a document was added; binary content adds none.
pub fn index_file(
    writer: &IndexWriter,
    schema: &Schema,
    project_root: &Path,
    file_path: &Path,
) -> Result<bool, String> {
    let metadata = fs::metadata(file_path)
        .map_err(|e| format!("Failed to read metadata for {:?}: {}", file_path, e))?;
    match prepare_doc(project_root, file_path, mtime_nanos(&metadata))? {
        Some(doc) => add_prepared_doc(writer, schema, doc).map(|()| true),
        None => Ok(false),
    }
}

pub fn delete_by_path(writer: &IndexWriter, schema: &Schema, relative_path: &str) {
    let path_exact_field = schema.get_field(FIELD_PATH_EXACT).unwrap();
    let term = tantivy::Term::from_field_text(path_exact_field, relative_path);
    writer.delete_term(term);
}

/// The mtime stored for one path, or `None` if the path is not indexed.
pub fn indexed_mtime(searcher: &Searcher, schema: &Schema, relative_path: &str) -> Option<u64> {
    let path_exact_field = schema.get_field(FIELD_PATH_EXACT).unwrap();
    let modified_field = schema.get_field(FIELD_MODIFIED).unwrap();
    let term = tantivy::Term::from_field_text(path_exact_field, relative_path);
    let query = TermQuery::new(term, IndexRecordOption::Basic);
    let address = searcher.search(&query, &DocSetCollector).ok()?;
    let doc: TantivyDocument = searcher.doc(address.into_iter().next()?).ok()?;
    doc.get_first(modified_field)?.as_u64()
}

pub fn all_indexed_mtimes(
    reader: &IndexReader,
    schema: &Schema,
) -> std::collections::HashMap<String, u64> {
    let searcher = reader.searcher();
    let path_exact_field = schema.get_field(FIELD_PATH_EXACT).unwrap();
    let modified_field = schema.get_field(FIELD_MODIFIED).unwrap();

    let mut map = std::collections::HashMap::new();

    for seg_reader in searcher.segment_readers() {
        let store = match seg_reader.get_store_reader(0) {
            Ok(s) => s,
            Err(_) => continue,
        };
        for doc_id in 0..seg_reader.max_doc() {
            if seg_reader.is_deleted(doc_id) {
                continue;
            }
            let doc: TantivyDocument = match store.get(doc_id) {
                Ok(d) => d,
                Err(_) => continue,
            };
            let path = doc
                .get_first(path_exact_field)
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let mtime = doc.get_first(modified_field).and_then(|v| v.as_u64());
            if let (Some(p), Some(m)) = (path, mtime) {
                map.insert(p, m);
            }
        }
    }

    map
}

pub fn compute_stats(
    index: &Index,
    reader: &IndexReader,
    project_root: &Path,
    index_dir: &Path,
) -> IndexStats {
    let searcher = reader.searcher();
    let num_docs = searcher.num_docs();
    let num_segments = searcher.segment_readers().len();

    let index_files_dir = index_dir.join("index");
    let index_size_bytes: u64 = index
        .directory()
        .list_managed_files()
        .iter()
        .filter_map(|p| fs::metadata(index_files_dir.join(p)).ok().map(|m| m.len()))
        .sum();

    IndexStats {
        num_docs,
        num_segments,
        index_size_bytes,
        project_root: project_root.to_string_lossy().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepare_doc_sniffs_unknown_extensions_only() {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        let nul_heavy = [b'a', 0, 0, 0, b'b'];
        std::fs::write(r.join("blob.xyz"), nul_heavy).unwrap();
        std::fs::write(r.join("odd.rs"), nul_heavy).unwrap();
        std::fs::write(r.join("latin1.xyz"), b"caf\xe9").unwrap();

        assert!(prepare_doc(r, &r.join("blob.xyz"), 0).unwrap().is_none());
        assert!(prepare_doc(r, &r.join("odd.rs"), 0).unwrap().is_some());
        let doc = prepare_doc(r, &r.join("latin1.xyz"), 7).unwrap().unwrap();
        assert_eq!((doc.body.as_str(), doc.modified), ("caf\u{fffd}", 7));
    }

    #[test]
    fn indexed_mtime_finds_one_path() {
        let dir = tempfile::tempdir().unwrap();
        let (root, index_dir) = (dir.path().join("project"), dir.path().join("index"));
        std::fs::create_dir_all(root.join("src")).unwrap();
        let file = root.join("src/a.rs");
        std::fs::write(&file, "fn a() {}").unwrap();

        let index = open_or_create_index(&index_dir).unwrap();
        let schema = index.schema();
        let mut writer = create_writer(&index).unwrap();
        index_file(&writer, &schema, &root, &file).unwrap();
        writer.commit().unwrap();
        let searcher = create_reader(&index).unwrap().searcher();

        let on_disk = mtime_nanos(&std::fs::metadata(&file).unwrap());
        assert_eq!(indexed_mtime(&searcher, &schema, "src/a.rs"), Some(on_disk));
        assert_eq!(indexed_mtime(&searcher, &schema, "src/a"), None);
    }

    #[test]
    fn second_writer_on_same_index_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let first = create_writer(&open_or_create_index(dir.path()).unwrap()).unwrap();
        let Err(err) = create_writer(&open_or_create_index(dir.path()).unwrap()) else {
            panic!("second writer acquired the lock");
        };
        assert!(err.contains("in use"), "{err}");
        drop(first);
        create_writer(&open_or_create_index(dir.path()).unwrap()).unwrap();
    }
}
