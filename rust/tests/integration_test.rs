use sakuin::internal::SearchResult;
use std::ffi::CString;
use std::fs;
use std::sync::{Condvar, Mutex, OnceLock};
use tempfile::TempDir;

// These tests share a global singleton (OnceLock<Mutex<Option<SakuinState>>>).
// We use #[serial] from the `serial_test` crate so they never run in parallel.
use serial_test::serial;

/// Shared condvar to wait for the async notification from the worker thread.
static NOTIFY_STATE: OnceLock<(Mutex<bool>, Condvar)> = OnceLock::new();

fn notify_state() -> &'static (Mutex<bool>, Condvar) {
    NOTIFY_STATE.get_or_init(|| (Mutex::new(false), Condvar::new()))
}

/// A fake `uv_async_send` that signals the condvar instead of waking a libuv loop.
/// This has the same signature: `int (*)(void*) -> int`.
unsafe extern "C" fn fake_uv_async_send(_handle: *mut std::os::raw::c_void) -> i32 {
    let (lock, cvar) = notify_state();
    let mut notified = lock.lock().unwrap();
    *notified = true;
    cvar.notify_all();
    0
}

/// Reset notification state before submitting a search.
fn reset_notify_state() {
    let (lock, _) = notify_state();
    let mut notified = lock.lock().unwrap();
    *notified = false;
}

/// Wait for the async notification from the worker, with a timeout.
fn wait_for_notification(timeout: std::time::Duration) -> bool {
    let (lock, cvar) = notify_state();
    let notified = lock.lock().unwrap();
    let (notified, _timeout_result) = cvar.wait_timeout_while(notified, timeout, |n| !*n).unwrap();
    *notified
}

fn fixtures_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
}

fn copy_fixture_dir(src: &std::path::Path, dst: &std::path::Path) {
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let dst_path = dst.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            fs::create_dir_all(&dst_path).unwrap();
            copy_fixture_dir(&entry.path(), &dst_path);
        } else {
            fs::copy(entry.path(), dst_path).unwrap();
        }
    }
}

/// Test helper: create a temporary project with some files.
fn create_test_project() -> TempDir {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    let fixture = fixtures_dir().join("test_project");
    copy_fixture_dir(&fixture, root);

    // Create a file that should be skipped (binary)
    fs::write(root.join("binary.bin"), [0u8, 1, 2, 3, 0, 255, 128]).unwrap();

    dir
}

/// Test helper: create a project with code-style identifiers for search testing.
fn create_code_project() -> TempDir {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    let fixture = fixtures_dir().join("code_project");
    copy_fixture_dir(&fixture, root);

    dir
}

/// Test helper: init with the index inside the project. Panics on failure.
fn init_only(project: &TempDir) {
    init_at(project.path(), &project.path().join(".sakuin"), None);
}

fn init_at(root: &std::path::Path, index_dir: &std::path::Path, config_json: Option<&str>) {
    let c_root = CString::new(root.to_str().unwrap()).unwrap();
    let c_idx = CString::new(index_dir.to_str().unwrap()).unwrap();
    let c_cfg = config_json.map(|c| CString::new(c).unwrap());
    let cfg_ptr = c_cfg.as_ref().map_or(std::ptr::null(), |c| c.as_ptr());
    sakuin::sakuin_init(c_root.as_ptr(), c_idx.as_ptr(), cfg_ptr)
        .into_result()
        .expect("sakuin_init should succeed");
}

fn init_and_build(project: &TempDir) {
    init_only(project);
    sakuin::internal::build_index().expect("build_index should succeed");
}

/// Test helper: synchronous search.
fn sync_search(query: &str) -> Vec<SearchResult> {
    let mut results = Vec::new();
    sakuin::internal::do_search_streaming(query, |batch| results.extend(batch))
        .unwrap_or_else(|e| panic!("search for {:?} failed: {}", query, e));
    results
}

/// Test helper: collect all file paths from search results.
fn result_paths(results: &[SearchResult]) -> Vec<String> {
    results
        .iter()
        .map(|r| r.path.clone())
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect()
}

#[test]
#[serial]
fn test_init_and_shutdown() {
    let project = create_test_project();
    init_and_build(&project);

    // Stats
    let mut stats_ptr: *mut sakuin::ffi::CIndexStats = std::ptr::null_mut();
    sakuin::sakuin_stats(&mut stats_ptr)
        .into_result()
        .expect("sakuin_stats should succeed");
    assert!(!stats_ptr.is_null(), "stats out-pointer should be set");
    let num_docs = unsafe { (*stats_ptr).num_docs };
    sakuin::sakuin_free_stats(stats_ptr);

    // We should have indexed at least 3-4 text files (not the binary)
    assert!(num_docs >= 3, "Expected at least 3 docs, got {}", num_docs);
    assert!(num_docs <= 5, "Expected at most 5 docs, got {}", num_docs);

    // Synchronous search
    let results = sync_search("hello");

    // "hello" should match hello.rs and possibly src/utils.rs (contains "Hello")
    assert!(
        !results.is_empty(),
        "Expected at least 1 search result for 'hello'"
    );

    let first = &results[0];
    assert!(!first.path.is_empty() && first.line >= 1, "{first:?}");
    assert!(first.snippet.to_lowercase().contains("hello"), "{first:?}");

    // Shutdown
    sakuin::sakuin_shutdown();
}

#[test]
#[serial]
fn test_incremental_update() {
    let project = create_test_project();
    let root = project.path();
    init_and_build(&project);

    // Add a new file
    fs::write(
        root.join("new_file.txt"),
        "This is a brand new file with unique content bananaphone.\n",
    )
    .unwrap();

    // Small delay to ensure mtime differs
    std::thread::sleep(std::time::Duration::from_millis(100));

    // Update index
    sakuin::internal::update_index().expect("update_index should succeed");

    // Search for the new content
    let results = sync_search("bananaphone");

    assert!(
        !results.is_empty(),
        "Should find the newly added file containing 'bananaphone'"
    );

    sakuin::sakuin_shutdown();
}

#[test]
#[serial]
fn test_async_search_with_result_slot() {
    let project = create_test_project();
    init_and_build(&project);

    // Register our fake async notifier.
    // We pass a dummy handle pointer (not dereferenced by fake_uv_async_send)
    // and our fake send function that signals a condvar.
    let dummy_handle = 0xDEAD_BEEF_usize as *mut std::os::raw::c_void;
    sakuin::sakuin_register_async_notifier(
        dummy_handle,
        fake_uv_async_send as unsafe extern "C" fn(*mut std::os::raw::c_void) -> i32,
    );

    // Reset notification state
    reset_notify_state();

    // Submit a search with generation 42, limit=0 (unlimited)
    let query = CString::new("hello").unwrap();
    sakuin::sakuin_search_submit(query.as_ptr(), 42, 0)
        .into_result()
        .expect("sakuin_search_submit should succeed");

    // Wait for the worker to notify us (may get batch + done messages)
    let notified = wait_for_notification(std::time::Duration::from_secs(5));
    assert!(notified, "Should have received async notification");

    // Small delay to let all messages arrive
    std::thread::sleep(std::time::Duration::from_millis(200));

    // Drain all messages from the queue
    let mut got_results = false;
    let mut got_done = false;
    let mut total_results = 0;

    loop {
        let result_ptr = sakuin::sakuin_search_take_result();
        if result_ptr.is_null() {
            break;
        }

        let msg = unsafe { &*result_ptr };
        assert_eq!(msg.generation, 42, "Generation should match");

        match msg.msg_type {
            sakuin::ffi::CSearchMessageType::Batch => {
                assert!(msg.results_len > 0, "Batch should have results");
                total_results += msg.results_len as usize;
                got_results = true;
            }
            sakuin::ffi::CSearchMessageType::Done => {
                got_done = true;
            }
            sakuin::ffi::CSearchMessageType::Error => {
                let err = unsafe { std::ffi::CStr::from_ptr(msg.error) }
                    .to_str()
                    .unwrap();
                panic!("Unexpected error message: {}", err);
            }
        }
        sakuin::sakuin_free_search_message(result_ptr);
    }

    assert!(
        got_results,
        "Should have received at least one batch of results"
    );
    assert!(got_done, "Should have received a done message");
    assert!(
        total_results > 0,
        "Expected at least 1 search result for 'hello'"
    );

    // Taking again should return null (queue is empty)
    let result_ptr2 = sakuin::sakuin_search_take_result();
    assert!(
        result_ptr2.is_null(),
        "Queue should be empty after draining"
    );

    sakuin::sakuin_shutdown();
}

// ============================================================================
// File deletion / incremental update with code project
// ============================================================================

#[test]
#[serial]
fn test_incremental_file_deletion() {
    let project = create_code_project();
    let root = project.path();
    init_and_build(&project);

    // Verify math.rs is indexed
    let results = sync_search("Vec3");
    assert!(!results.is_empty(), "Vec3 should be found before deletion");

    // Delete math.rs
    fs::remove_file(root.join("src/math.rs")).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(100));

    // Incremental update
    sakuin::internal::update_index().expect("update_index should succeed");

    // Vec3 should now only appear in results if another file references it
    // (it shouldn't, since we only defined it in math.rs)
    let results = sync_search("Vec3");
    let paths = result_paths(&results);
    assert!(
        !paths.iter().any(|p| p.contains("math.rs")),
        "math.rs should no longer appear after deletion"
    );

    sakuin::sakuin_shutdown();
}

#[test]
#[serial]
fn test_incremental_file_addition() {
    let project = create_code_project();
    let root = project.path();
    init_and_build(&project);

    // Add a new file with a unique identifier
    fs::write(
        root.join("src/networking.rs"),
        "pub fn connect_to_remote_server(host: &str, port: u16) -> Result<(), Error> {\n    todo!()\n}\n",
    )
    .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(100));

    sakuin::internal::update_index().expect("update_index should succeed");

    let results = sync_search("connect_to_remote_server");
    assert!(
        !results.is_empty(),
        "Should find newly added file containing 'connect_to_remote_server'"
    );

    sakuin::sakuin_shutdown();
}

// ============================================================================
// Init with custom / invalid config JSON
// ============================================================================

#[test]
#[serial]
fn test_init_with_config_json() {
    let project = create_test_project();
    let root = project.path();
    let index_dir = root.join(".sakuin");

    let config_json = r#"{"max_file_size":524288,"ignore_patterns":[],"include_extensions":null,"respect_gitignore":false}"#;

    let c_root = CString::new(root.to_str().unwrap()).unwrap();
    let c_idx = CString::new(index_dir.to_str().unwrap()).unwrap();
    let c_cfg = CString::new(config_json).unwrap();

    sakuin::sakuin_init(c_root.as_ptr(), c_idx.as_ptr(), c_cfg.as_ptr())
        .into_result()
        .expect("sakuin_init with valid config JSON should succeed");

    sakuin::internal::build_index().expect("build_index should succeed");

    let results = sync_search("hello");
    assert!(
        !results.is_empty(),
        "Expected results after init with custom config"
    );

    sakuin::sakuin_shutdown();
}

#[test]
#[serial]
fn test_init_with_invalid_config_json() {
    let project = create_test_project();
    let root = project.path();
    let index_dir = root.join(".sakuin");

    let c_root = CString::new(root.to_str().unwrap()).unwrap();
    let c_idx = CString::new(index_dir.to_str().unwrap()).unwrap();
    let c_cfg = CString::new("{not_valid_json}").unwrap();

    let err = sakuin::sakuin_init(c_root.as_ptr(), c_idx.as_ptr(), c_cfg.as_ptr())
        .into_result()
        .expect_err("sakuin_init with invalid config JSON should fail");
    assert!(
        err.contains("Failed to parse config JSON"),
        "Unexpected error: {}",
        err
    );
}

// ============================================================================
// sakuin_build_index_async + sakuin_indexing_take_event
// ============================================================================

/// Poll until the indexing "done" event arrives and return its file count, or
/// panic on timeout.
fn wait_for_indexing_done(timeout: std::time::Duration) -> u64 {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        assert!(
            std::time::Instant::now() < deadline,
            "Timed out waiting for indexing 'done' event"
        );

        wait_for_notification(std::time::Duration::from_millis(500));
        reset_notify_state();

        let event_ptr = sakuin::sakuin_indexing_take_event();
        if event_ptr.is_null() {
            continue;
        }

        let event = unsafe { &*event_ptr };
        let done = event.done;
        let status = event.status;
        let has_error = !event.error.is_null();
        let error_msg = if has_error {
            unsafe { std::ffi::CStr::from_ptr(event.error) }
                .to_str()
                .unwrap()
                .to_string()
        } else {
            String::new()
        };
        sakuin::sakuin_free_indexing_event(event_ptr);

        match status {
            sakuin::ffi::CIndexingStatus::Done => return done,
            sakuin::ffi::CIndexingStatus::Error => panic!("Async indexing error: {}", error_msg),
        }
    }
}

#[test]
#[serial]
fn test_async_build_index() {
    let project = create_test_project();
    init_only(&project);

    let dummy_handle = 0xDEAD_BEEF_usize as *mut std::os::raw::c_void;
    sakuin::sakuin_register_async_notifier(
        dummy_handle,
        fake_uv_async_send as unsafe extern "C" fn(*mut std::os::raw::c_void) -> i32,
    );

    reset_notify_state();

    sakuin::sakuin_build_index_async()
        .into_result()
        .expect("sakuin_build_index_async should succeed");

    let done = wait_for_indexing_done(std::time::Duration::from_secs(10));
    assert!(
        done >= 3,
        "Expected at least 3 files indexed in done event, got: {}",
        done
    );

    // Index should be usable after async build.
    let results = sync_search("hello");
    assert!(!results.is_empty(), "Should find results after async build");

    sakuin::sakuin_shutdown();
}

/// Lua closes the uv handle right after sakuin_shutdown, so no thread may
/// wake it afterwards, and the next session must not see stale events.
#[test]
#[serial]
fn test_shutdown_during_async_build_is_quiet() {
    let project = create_test_project();
    init_only(&project);
    sakuin::sakuin_register_async_notifier(
        0xDEAD_BEEF_usize as *mut std::os::raw::c_void,
        fake_uv_async_send as unsafe extern "C" fn(*mut std::os::raw::c_void) -> i32,
    );
    sakuin::sakuin_build_index_async().into_result().unwrap();
    sakuin::sakuin_shutdown();

    reset_notify_state();
    assert!(!wait_for_notification(std::time::Duration::from_millis(
        300
    )));
    assert!(sakuin::sakuin_indexing_take_event().is_null());

    // Same index dir is reusable straight away (writer lock released).
    init_only(&project);
    sakuin::sakuin_shutdown();
}

/// Two jobs that both see a file as missing from the index would both add it.
#[test]
#[serial]
fn test_overlapping_updates_do_not_duplicate_docs() {
    let project = TempDir::new().unwrap();
    init_and_build(&project);
    for i in 0..300 {
        fs::write(project.path().join(format!("f{i}.txt")), "x\n").unwrap();
    }

    let jobs: Vec<_> = (0..2)
        .map(|_| std::thread::spawn(|| sakuin::internal::update_index().unwrap()))
        .collect();
    for job in jobs {
        job.join().unwrap();
    }

    assert_eq!(sakuin::internal::stats().unwrap().num_docs, 300);
    sakuin::sakuin_shutdown();
}

/// A sync cancelled mid-walk has seen only part of the tree. It must not treat
/// the files it never reached as deleted.
#[test]
#[serial]
fn test_shutdown_during_sync_keeps_index() {
    let project = TempDir::new().unwrap();
    for i in 0..500 {
        fs::write(project.path().join(format!("f{i}.txt")), "x\n").unwrap();
    }
    init_and_build(&project);
    sakuin::sakuin_shutdown();

    init_only(&project);
    sakuin::sakuin_update_index_async().into_result().unwrap();
    sakuin::sakuin_shutdown();

    init_only(&project);
    assert_eq!(sakuin::internal::stats().unwrap().num_docs, 500);
    sakuin::sakuin_shutdown();
}

#[test]
#[serial]
fn test_async_update_index() {
    let project = create_test_project();
    let root = project.path();
    init_and_build(&project);

    let dummy_handle = 0xDEAD_BEEF_usize as *mut std::os::raw::c_void;
    sakuin::sakuin_register_async_notifier(
        dummy_handle,
        fake_uv_async_send as unsafe extern "C" fn(*mut std::os::raw::c_void) -> i32,
    );

    // Add a file so the incremental update has real work to do.
    fs::write(
        root.join("async_update_marker.txt"),
        "unique async update content xyzzy",
    )
    .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(100));

    reset_notify_state();

    sakuin::sakuin_update_index_async()
        .into_result()
        .expect("sakuin_update_index_async should succeed");

    wait_for_indexing_done(std::time::Duration::from_secs(10));

    // The new file should now be searchable.
    let results = sync_search("xyzzy");
    assert!(
        !results.is_empty(),
        "Should find newly added file after async update"
    );

    sakuin::sakuin_shutdown();
}

// ============================================================================
// sakuin_start_watcher
// ============================================================================

#[test]
#[serial]
fn test_watcher_double_start() {
    let project = create_test_project();
    init_and_build(&project);

    sakuin::sakuin_start_watcher()
        .into_result()
        .expect("first sakuin_start_watcher should succeed");

    // Every finished sync asks for the watcher, so asking twice is not an error.
    sakuin::sakuin_start_watcher()
        .into_result()
        .expect("second sakuin_start_watcher should be a no-op");

    sakuin::sakuin_shutdown();
}

/// The watcher is asynchronous (OS event delivery, then a debounce), so poll.
fn eventually(mut check: impl FnMut() -> bool) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while std::time::Instant::now() < deadline {
        if check() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    false
}

/// Init + build + watch. The index lives outside the project, as it does under
/// Neovim: inside, the watcher would react to its own index writes.
fn watch_project(project: &TempDir, index: &TempDir, config_json: Option<&str>) {
    init_at(project.path(), index.path(), config_json);
    sakuin::internal::build_index().expect("build_index should succeed");
    sakuin::sakuin_start_watcher()
        .into_result()
        .expect("sakuin_start_watcher should succeed");
}

#[test]
#[serial]
fn test_watcher_follows_saves_and_directory_renames() {
    let (project, index) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let root = project.path();
    fs::create_dir_all(root.join("src/old")).unwrap();
    fs::write(root.join("src/old/a.rs"), "fn moved_with_its_dir() {}\n").unwrap();
    watch_project(&project, &index, None);

    fs::write(root.join("src/saved.rs"), "fn saved_while_watching() {}\n").unwrap();
    assert!(eventually(
        || !sync_search("saved_while_watching").is_empty()
    ));

    // A rename is one event for the directory and none for the files in it.
    fs::rename(root.join("src/old"), root.join("src/new")).unwrap();
    assert!(eventually(|| sync_search("moved_with_its_dir")
        .iter()
        .any(|r| r.path == "src/new/a.rs")));

    sakuin::sakuin_shutdown();
}

/// A save must not index what a build would skip.
#[test]
#[serial]
fn test_watcher_respects_include_patterns() {
    let (project, index) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let root = project.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("docs")).unwrap();
    let config = r#"{"max_file_size":1048576,"ignore_patterns":[],"include_patterns":["src/**"],"respect_gitignore":false}"#;
    watch_project(&project, &index, Some(config));

    fs::write(root.join("docs/notes.md"), "outside_the_whitelist\n").unwrap();
    fs::write(root.join("src/in.rs"), "inside_the_whitelist\n").unwrap();
    // Events are handled in order, so once the second file is searchable the
    // first one has been looked at too.
    assert!(eventually(
        || !sync_search("inside_the_whitelist").is_empty()
    ));
    assert!(sync_search("outside_the_whitelist").is_empty());

    sakuin::sakuin_shutdown();
}

/// A build tool writing into an ignored folder must not make the watcher
/// commit the index several times a second.
#[test]
#[serial]
fn test_watcher_does_not_commit_for_ignored_files() {
    let (project, index) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let root = project.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("target")).unwrap();
    fs::write(root.join("src/a.rs"), "fn a() {}\n").unwrap();
    watch_project(&project, &index, None); // the default config ignores target/

    // Every commit stamps the index metadata with a new number.
    let commit_stamp = || {
        let meta = fs::read_to_string(index.path().join("index/meta.json")).unwrap();
        serde_json::from_str::<serde_json::Value>(&meta).unwrap()["opstamp"].as_u64()
    };
    let before = commit_stamp();

    fs::write(root.join("target/out.o"), "ignored_build_output\n").unwrap();
    // Nothing signals "the watcher looked and did nothing": wait out its debounce.
    std::thread::sleep(std::time::Duration::from_secs(1));
    assert_eq!(commit_stamp(), before);

    // The watcher was alive all along.
    fs::write(root.join("src/b.rs"), "fn still_watching() {}\n").unwrap();
    assert!(eventually(|| !sync_search("still_watching").is_empty()));
    assert!(commit_stamp() > before);

    sakuin::sakuin_shutdown();
}

fn git(root: &std::path::Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "git {:?}: {}", args, stderr);
}

/// A git repository with two committed files on `main`.
fn create_git_project() -> TempDir {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["config", "user.email", "test@test.com"]);
    git(root, &["config", "user.name", "Test"]);
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("src/main.rs"),
        "fn main() { println!(\"hello\"); }\n",
    )
    .unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "pub fn original_function() -> i32 { 42 }\n",
    )
    .unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "initial commit"]);
    dir
}

/// A checkout changes, adds and deletes files under a running watcher.
#[test]
#[serial]
fn test_watcher_follows_branch_switch() {
    let project = create_git_project();
    let index = TempDir::new().unwrap();
    let root = project.path();
    git(root, &["checkout", "-q", "-b", "feature"]);
    fs::write(root.join("src/lib.rs"), "pub fn replaced_function() {}\n").unwrap();
    fs::write(root.join("src/extra.rs"), "pub fn feature_only_fn() {}\n").unwrap();
    fs::remove_file(root.join("src/main.rs")).unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "feature"]);
    git(root, &["checkout", "-q", "main"]);

    watch_project(&project, &index, None);
    assert!(!sync_search("original_function").is_empty());

    git(root, &["checkout", "-q", "feature"]);
    assert!(eventually(|| {
        !sync_search("replaced_function").is_empty()
            && !sync_search("feature_only_fn").is_empty()
            && sync_search("original_function").is_empty()
            && sync_search("println").is_empty()
    }));
    // lib.rs and extra.rs, each stored once.
    assert_eq!(sakuin::internal::stats().unwrap().num_docs, 2);

    sakuin::sakuin_shutdown();
}

// ============================================================================
// sakuin_search_cancel
// ============================================================================

#[test]
#[serial]
fn test_search_cancel() {
    let project = create_code_project();
    init_and_build(&project);

    let dummy_handle = 0xDEAD_BEEF_usize as *mut std::os::raw::c_void;
    sakuin::sakuin_register_async_notifier(
        dummy_handle,
        fake_uv_async_send as unsafe extern "C" fn(*mut std::os::raw::c_void) -> i32,
    );

    reset_notify_state();

    // Submit and immediately cancel.
    let query = CString::new("ThreadPool").unwrap();
    sakuin::sakuin_search_submit(query.as_ptr(), 99, 0)
        .into_result()
        .expect("sakuin_search_submit should succeed");
    sakuin::sakuin_search_cancel();

    // Give the worker time to process the cancellation.
    std::thread::sleep(std::time::Duration::from_millis(200));

    // The cancel landed before the worker picked the request up, so nothing is
    // delivered. A terminal Done still arrives, so the Lua side can unwind.
    let mut messages = Vec::new();
    loop {
        let ptr = sakuin::sakuin_search_take_result();
        if ptr.is_null() {
            break;
        }
        messages.push(unsafe { ((*ptr).generation, (*ptr).msg_type) });
        sakuin::sakuin_free_search_message(ptr);
    }
    assert!(messages == [(99, sakuin::ffi::CSearchMessageType::Done)]);

    sakuin::sakuin_shutdown();
}
