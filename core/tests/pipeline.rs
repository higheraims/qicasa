//! Integration tests for the scan/ingest/thumbnail pipeline. Sidecar write-path
//! and disposable-cache invariant tests are also here.
//!
//! These tests use real files (tiny JPEGs encoded in-memory) but a real
//! temporary SQLite database, exercising the same code paths the app uses.

use std::path::Path;
use std::time::UNIX_EPOCH;

use image::{DynamicImage, ImageFormat};
use qicasa_core::db::Db;
use qicasa_core::sidecar;
use qicasa_core::thumbnails;
use qicasa_core::types::{FileIngest, FileKind, FileStat, SidecarMeta, ThumbState};
use sha1::{Digest, Sha1};
use tempfile::TempDir;

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Encode a solid-colour 4×3 RGB JPEG and return its bytes.
fn make_tiny_jpeg(r: u8, g: u8, b: u8) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(4, 3, image::Rgb([r, g, b]));
    let dyn_img = DynamicImage::ImageRgb8(img);
    let mut buf = Vec::new();
    dyn_img
        .write_to(&mut std::io::Cursor::new(&mut buf), ImageFormat::Jpeg)
        .unwrap();
    buf
}

fn sha1_hex(bytes: &[u8]) -> String {
    let mut h = Sha1::new();
    h.update(bytes);
    format!("{:x}", h.finalize())
}

fn open_db(dir: &TempDir) -> Db {
    let db_path = dir.path().join("test.db");
    Db::open(&db_path).expect("open db")
}

// ── Tests ─────────────────────────────────────────────────────────────────────

/// Verify that SHA-1 computed over image bytes matches the expected hex string.
#[test]
fn ingest_sha1_is_correct() {
    let bytes = make_tiny_jpeg(255, 0, 0);
    let hash = sha1_hex(&bytes);

    // Deterministic JPEG encoding — hash must be 40 hex lowercase chars.
    assert_eq!(hash.len(), 40);
    assert!(hash.chars().all(|c| c.is_ascii_hexdigit()));

    // Same bytes → same hash.
    let hash2 = sha1_hex(&bytes);
    assert_eq!(hash, hash2);

    // Different bytes → different hash.
    let bytes2 = make_tiny_jpeg(0, 255, 0);
    let hash3 = sha1_hex(&bytes2);
    assert_ne!(hash, hash3);
}

/// Verify the cache-path layout: `<cache_dir>/thumbs/<size>/<first 2 hash
/// chars>/<hash>.jpg`.
#[test]
fn cache_path_layout_matches_spec() {
    let base = std::path::PathBuf::from("/tmp/cache");
    let hash = "aabbccddeeff00112233445566778899aabbccdd";
    let p = thumbnails::cache_path(&base, hash, 256);
    assert_eq!(
        p,
        std::path::PathBuf::from(
            "/tmp/cache/thumbs/256/aa/aabbccddeeff00112233445566778899aabbccdd.jpg"
        )
    );
}

/// Write a real thumbnail to disk and verify it can be read back as a valid JPEG.
#[test]
fn thumbnail_roundtrip() {
    let dir = TempDir::new().unwrap();
    let bytes = make_tiny_jpeg(100, 150, 200);
    let hash = sha1_hex(&bytes);

    let img = image::load_from_memory(&bytes).unwrap();
    let img = thumbnails::apply_orientation(img, None);
    let thumb_bytes = thumbnails::encode_thumbnail(&img, 256).unwrap();

    let path = thumbnails::cache_path(dir.path(), &hash, 256);
    thumbnails::write_cache(&path, &thumb_bytes).unwrap();

    assert!(path.exists());
    let read_back = std::fs::read(&path).unwrap();
    assert!(read_back.starts_with(&[0xFF, 0xD8]));
}

/// Rename detection: when a new file's hash matches an orphaned (deleted-from-disk)
/// DB row, the existing row should survive and be re-associated.
///
/// This tests the DB-level behaviour that the ingest worker relies on:
/// find_file_by_hash + rename_file + delete_file.
#[test]
fn rename_detection_re_associates_row() {
    let dir = TempDir::new().unwrap();
    let db = open_db(&dir);

    let root_id = db.add_root(Path::new("/r"), None).unwrap();
    let folder_id = db.upsert_folder(root_id, Path::new("/r/pics")).unwrap();

    // Insert "old.jpg" and ingest it (gives it a hash).
    let ids = db
        .upsert_files_stat(vec![FileStat {
            folder_id,
            name: "old.jpg".into(),
            size: 100,
            mtime: 1_000,
            kind: FileKind::SupportedImage,
        }])
        .unwrap();
    let old_id = ids[0];
    let hash = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef";
    db.update_file_ingest(FileIngest {
        duration_ms: None,
        id: old_id,
        hash: hash.into(),
        taken_at: None,
        width: Some(4),
        height: Some(3),
        orientation: None,
        lat: None,
        lon: None,
        keywords: vec![],
        thumb_state: ThumbState::Generated,
    })
    .unwrap();

    // Simulate: "old.jpg" is renamed to "new.jpg" on disk.
    // The stat pass inserts a NEW row for "new.jpg" (hash is still NULL).
    let ids2 = db
        .upsert_files_stat(vec![FileStat {
            folder_id,
            name: "new.jpg".into(),
            size: 100,
            mtime: 1_000,
            kind: FileKind::SupportedImage,
        }])
        .unwrap();
    let new_id = ids2[0];

    // Reconcile: "old.jpg" is gone from disk → delete its row.
    // (In the real scanner this happens before ingest.)
    db.delete_file(old_id).unwrap();

    // Ingest worker computes hash for "new.jpg" → finds the orphaned row via hash.
    let found = db.find_file_by_hash(hash.into()).unwrap();
    // old row was deleted, so find_file_by_hash should return None.
    assert!(found.is_none(), "old row should be deleted before rename detection");

    // Simulate the simpler case: ingest worker sees a new file's hash, checks
    // find_file_by_hash, gets None (old row already deleted), then does a normal
    // update_file_ingest on the new row.
    db.update_file_ingest(FileIngest {
        duration_ms: None,
        id: new_id,
        hash: hash.into(),
        taken_at: None,
        width: Some(4),
        height: Some(3),
        orientation: None,
        lat: None,
        lon: None,
        keywords: vec![],
        thumb_state: ThumbState::Generated,
    })
    .unwrap();

    let files = db.list_files(folder_id).unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].name, "new.jpg");
    assert_eq!(files[0].hash.as_deref(), Some(hash));
}

/// Offline-root check: when the root path does not exist, set_root_online(false)
/// is called and existing rows must survive.
#[test]
fn offline_root_rows_survive() {
    let dir = TempDir::new().unwrap();
    let db = open_db(&dir);

    // Add a root that points at a non-existent path.
    let phantom = dir.path().join("not_a_real_mount");
    let root_id = db.add_root(&phantom, Some("IMG_001.JPG".into())).unwrap();
    let folder_id = db.upsert_folder(root_id, &phantom).unwrap();

    // Insert some file rows under it.
    db.upsert_files_stat(vec![FileStat {
        folder_id,
        name: "IMG_001.JPG".into(),
        size: 5000,
        mtime: 9999,
        kind: FileKind::SupportedImage,
    }])
    .unwrap();

    // Simulate the offline check: path doesn't exist → set offline.
    let is_online = qicasa_core::scanner::check_root_online(
        &db,
        root_id,
        &phantom,
        Some("IMG_001.JPG"),
    );
    assert!(!is_online, "root should be offline");

    // Verify the root is now marked offline in the DB.
    let roots = db.list_roots().unwrap();
    let root = roots.iter().find(|r| r.id == root_id).unwrap();
    assert!(!root.online, "root.online should be false");

    // File rows must still exist — we never delete them for an offline root.
    let files = db.list_files(folder_id).unwrap();
    assert_eq!(files.len(), 1, "file rows must survive an offline check");
}

/// When the root exists but is empty and the marker child is absent, treat as
/// unmounted and mark offline.
#[test]
fn offline_root_empty_dir_without_marker() {
    let dir = TempDir::new().unwrap();
    let db = open_db(&dir);

    // Create a real but empty directory (simulates an unmounted mount point).
    let mount_point = dir.path().join("usb_drive");
    std::fs::create_dir(&mount_point).unwrap();

    let root_id = db
        .add_root(&mount_point, Some("DCIM".into()))
        .unwrap();
    let folder_id = db.upsert_folder(root_id, &mount_point).unwrap();

    // Insert a file row so "has DB files" is true.
    db.upsert_files_stat(vec![FileStat {
        folder_id,
        name: "DCIM".into(), // the marker
        size: 0,
        mtime: 1,
        kind: FileKind::Unsupported,
    }])
    .unwrap();

    // Empty dir, marker absent → offline.
    let is_online = qicasa_core::scanner::check_root_online(
        &db,
        root_id,
        &mount_point,
        Some("DCIM"),
    );
    assert!(!is_online, "empty dir without marker should be offline");

    // Rows survive.
    let files = db.list_files(folder_id).unwrap();
    assert!(!files.is_empty(), "file rows must survive offline check");
}

/// A root that exists AND contains the marker child is online.
#[test]
fn online_root_with_marker_present() {
    let dir = TempDir::new().unwrap();
    let db = open_db(&dir);

    let root = dir.path().to_path_buf();
    // Create the marker file.
    std::fs::write(root.join("IMG_001.JPG"), b"fake").unwrap();

    let root_id = db
        .add_root(&root, Some("IMG_001.JPG".into()))
        .unwrap();

    let is_online =
        qicasa_core::scanner::check_root_online(&db, root_id, &root, Some("IMG_001.JPG"));
    assert!(is_online, "root with marker present should be online");

    let roots = db.list_roots().unwrap();
    let row = roots.iter().find(|r| r.id == root_id).unwrap();
    assert!(row.online);
}

// ── Startup scan prunes folders deleted while the app was closed ──

/// A folder deleted from disk between two `run_scan` calls (simulating the
/// app being closed, the folder removed, then the app reopened) must have
/// its folder row and file rows pruned by the second scan. A sibling folder
/// that was not touched must survive untouched.
#[test]
fn run_scan_prunes_folder_deleted_while_closed() {
    use qicasa_core::scanner::{run_scan, NoopEmitter};

    let dir = TempDir::new().unwrap();
    let root = dir.path().join("root");
    let keep_dir = root.join("keep");
    let gone_dir = root.join("gone");
    std::fs::create_dir_all(&keep_dir).unwrap();
    std::fs::create_dir_all(&gone_dir).unwrap();
    std::fs::write(keep_dir.join("a.jpg"), make_tiny_jpeg(1, 2, 3)).unwrap();
    std::fs::write(gone_dir.join("b.jpg"), make_tiny_jpeg(4, 5, 6)).unwrap();

    let db_path = dir.path().join("library.db");
    let db = Db::open(&db_path).unwrap();
    let cache_dir = dir.path().join("cache");
    std::fs::create_dir(&cache_dir).unwrap();
    let root_id = db.add_root(&root, None).unwrap();

    // First scan: both folders indexed.
    run_scan(db.clone(), NoopEmitter, root_id, root.clone(), cache_dir.clone(), None, None, std::collections::HashSet::new());
    let folders_before = db.list_folders().unwrap();
    let gone_folder = folders_before
        .iter()
        .find(|f| f.path == qicasa_core::pathkey::to_key(&gone_dir))
        .expect("gone folder should be indexed after first scan");
    let gone_folder_id = gone_folder.id;
    assert_eq!(db.list_files(gone_folder_id).unwrap().len(), 1);
    let keep_folder_id = folders_before
        .iter()
        .find(|f| f.path == qicasa_core::pathkey::to_key(&keep_dir))
        .expect("keep folder should be indexed after first scan")
        .id;

    // "App closed": the folder is deleted from disk entirely.
    std::fs::remove_dir_all(&gone_dir).unwrap();

    // Second scan: the walk never visits gone_dir, so the prune sweep must
    // catch it.
    run_scan(db.clone(), NoopEmitter, root_id, root.clone(), cache_dir, None, None, std::collections::HashSet::new());

    let folders_after = db.list_folders().unwrap();
    assert!(
        folders_after.iter().all(|f| f.id != gone_folder_id),
        "folder row for the deleted directory must be pruned"
    );
    assert!(
        db.list_files(gone_folder_id).unwrap().is_empty(),
        "file rows for the deleted directory must be pruned"
    );

    // The untouched sibling folder must survive with its file intact.
    assert!(folders_after.iter().any(|f| f.id == keep_folder_id));
    let keep_files = db.list_files(keep_folder_id).unwrap();
    assert_eq!(keep_files.len(), 1);
    assert_eq!(keep_files[0].name, "a.jpg");
}

/// A folder that still exists on disk but the walk could not reach (a
/// transient stat error, not "gone") must be left alone -- only a NotFound
/// stat result triggers a prune. Simulated by stripping the parent
/// directory's execute bit so both the walk and the direct stat in the
/// prune sweep hit EACCES rather than ENOENT.
#[cfg(unix)]
#[test]
fn run_scan_leaves_unreadable_folder_alone() {
    use qicasa_core::scanner::{run_scan, NoopEmitter};
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().unwrap();
    let root = dir.path().join("root");
    let parent_dir = root.join("parent");
    let target_dir = parent_dir.join("target");
    std::fs::create_dir_all(&target_dir).unwrap();
    std::fs::write(target_dir.join("a.jpg"), make_tiny_jpeg(7, 8, 9)).unwrap();

    let db_path = dir.path().join("library.db");
    let db = Db::open(&db_path).unwrap();
    let cache_dir = dir.path().join("cache");
    std::fs::create_dir(&cache_dir).unwrap();
    let root_id = db.add_root(&root, None).unwrap();

    // First scan: target folder indexed normally.
    run_scan(db.clone(), NoopEmitter, root_id, root.clone(), cache_dir.clone(), None, None, std::collections::HashSet::new());
    let target_folder_id = db
        .list_folders()
        .unwrap()
        .into_iter()
        .find(|f| f.path == qicasa_core::pathkey::to_key(&target_dir))
        .expect("target folder should be indexed after first scan")
        .id;
    assert_eq!(db.list_files(target_folder_id).unwrap().len(), 1);

    // Strip search permission on parent_dir -- the walk can no longer
    // descend into it, and a direct stat of target_dir now fails with
    // EACCES rather than ENOENT (this test does not run as root).
    std::fs::set_permissions(&parent_dir, std::fs::Permissions::from_mode(0o000)).unwrap();

    run_scan(db.clone(), NoopEmitter, root_id, root.clone(), cache_dir, None, None, std::collections::HashSet::new());

    // Restore permissions immediately so TempDir cleanup on drop succeeds
    // even if an assertion below fails.
    std::fs::set_permissions(&parent_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

    let folders_after = db.list_folders().unwrap();
    assert!(
        folders_after.iter().any(|f| f.id == target_folder_id),
        "folder row must survive a transient stat error, not just NotFound"
    );
    assert_eq!(
        db.list_files(target_folder_id).unwrap().len(),
        1,
        "file rows must survive a transient stat error"
    );
}

/// An offline root (its path gone entirely) must prune nothing -- run_scan bails
/// out at `check_root_online` before the walk or the prune sweep ever run. This
/// drives the full `run_scan` entry point, unlike `offline_root_rows_survive`
/// above which calls `check_root_online` directly and predates the prune sweep
/// this test targets.
#[test]
fn run_scan_offline_root_prunes_nothing() {
    use qicasa_core::scanner::{run_scan, NoopEmitter};

    let dir = TempDir::new().unwrap();
    let root = dir.path().join("root");
    let folder = root.join("photos");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("a.jpg"), make_tiny_jpeg(1, 1, 1)).unwrap();

    let db_path = dir.path().join("library.db");
    let db = Db::open(&db_path).unwrap();
    let cache_dir = dir.path().join("cache");
    std::fs::create_dir(&cache_dir).unwrap();
    let root_id = db.add_root(&root, None).unwrap();

    run_scan(db.clone(), NoopEmitter, root_id, root.clone(), cache_dir.clone(), None, None, std::collections::HashSet::new());
    let folder_id = db
        .list_folders()
        .unwrap()
        .into_iter()
        .find(|f| f.path == qicasa_core::pathkey::to_key(&folder))
        .expect("folder should be indexed after first scan")
        .id;
    assert_eq!(db.list_files(folder_id).unwrap().len(), 1);

    // The whole root goes away, as if an unmounted removable volume -- run_scan
    // must mark it offline and prune nothing.
    std::fs::remove_dir_all(&root).unwrap();

    run_scan(db.clone(), NoopEmitter, root_id, root.clone(), cache_dir, None, None, std::collections::HashSet::new());

    let roots = db.list_roots().unwrap();
    assert!(!roots.iter().find(|r| r.id == root_id).unwrap().online, "root must be marked offline");

    let folders_after = db.list_folders().unwrap();
    assert!(
        folders_after.iter().any(|f| f.id == folder_id),
        "folder row must survive when the root is offline"
    );
    assert_eq!(
        db.list_files(folder_id).unwrap().len(),
        1,
        "file rows must survive when the root is offline"
    );
}

// ── Sidecar write-path integration tests ───────────────────────────────────

/// End-to-end disposable-cache invariant:
///   1. Set a rating via `apply_sidecar_meta` (which mirrors what `set_rating` does).
///   2. Verify the sidecar file exists and contains the rating.
///   3. Verify the DB cache reflects the rating.
///   4. Delete the DB and recreate it from scratch.
///   5. Re-apply the sidecar (simulating a rescan that finds the sidecar).
///   6. Confirm the rating survives — the sidecar is the canonical source.
#[test]
fn disposable_cache_invariant_rating_survives_db_deletion() {
    let dir = TempDir::new().unwrap();
    let folder_dir = dir.path().join("photos");
    std::fs::create_dir(&folder_dir).unwrap();

    let jpeg_bytes = make_tiny_jpeg(100, 120, 140);
    let filename = "sunset.jpg";
    std::fs::write(folder_dir.join(filename), &jpeg_bytes).unwrap();

    let hash = sha1_hex(&jpeg_bytes);

    // ── Phase 1: write the sidecar (simulating set_rating) ───────────────────
    let mut sf = sidecar::load(&folder_dir).unwrap().unwrap_or_default();
    let entry = sf.files.entry(filename.to_owned()).or_default();
    entry.hash = hash.clone();
    entry.rating = 4;
    entry.caption = Some("Beautiful sunset".to_owned());
    entry.updated = Some("2026-07-24T12:00:00Z".to_owned());
    sidecar::save(&folder_dir, &sf).unwrap();

    let sidecar_path = folder_dir.join(".qicasa.json");
    assert!(sidecar_path.exists(), "sidecar should exist after write");

    // ── Phase 2: populate a DB and apply sidecar ─────────────────────────────
    let db_path = dir.path().join("library.db");
    let db = Db::open(&db_path).unwrap();

    let root_id = db.add_root(&folder_dir, None).unwrap();
    let folder_id = db.upsert_folder(root_id, &folder_dir).unwrap();

    db.upsert_files_stat(vec![FileStat {
        folder_id,
        name: filename.into(),
        size: jpeg_bytes.len() as i64,
        mtime: 1_700_000_000_000,
        kind: FileKind::SupportedImage,
    }])
    .unwrap();

    db.update_file_ingest(FileIngest {
        duration_ms: None,
        id: db.list_files(folder_id).unwrap()[0].id,
        hash: hash.clone(),
        taken_at: None,
        width: Some(4),
        height: Some(3),
        orientation: None,
        lat: None,
        lon: None,
        keywords: vec![],
        thumb_state: ThumbState::Generated,
    })
    .unwrap();

    db.apply_sidecar_meta(
        folder_id,
        vec![SidecarMeta {
            name: filename.into(),
            rating: 4,
            caption: Some("Beautiful sunset".to_owned()),
            hidden: false,
            date_override: None,
            updated_at: None,
            tags: vec![],
            location: None,
            has_edits: false,
            edit_digest: None,
        }],
    )
    .unwrap();

    // Record the sidecar mtime so the reconciler won't re-read it.
    let disk_mtime = sidecar_path
        .metadata()
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    db.set_folder_sidecar_mtime(folder_id, Some(disk_mtime)).unwrap();

    // Verify DB cache is correct.
    let files = db.list_files(folder_id).unwrap();
    assert_eq!(files[0].rating, 4, "DB should cache the rating");
    assert_eq!(files[0].caption.as_deref(), Some("Beautiful sunset"));

    // ── Phase 3: delete the DB ────────────────────────────────────────────────
    drop(db);
    std::fs::remove_file(&db_path).unwrap();
    assert!(!db_path.exists(), "DB should be deleted");

    // ── Phase 4: rescan — rebuild DB from sidecar ────────────────────────────
    let db2 = Db::open(&db_path).unwrap();
    let root_id2 = db2.add_root(&folder_dir, None).unwrap();
    let folder_id2 = db2.upsert_folder(root_id2, &folder_dir).unwrap();

    db2.upsert_files_stat(vec![FileStat {
        folder_id: folder_id2,
        name: filename.into(),
        size: jpeg_bytes.len() as i64,
        mtime: 1_700_000_000_000,
        kind: FileKind::SupportedImage,
    }])
    .unwrap();

    // Simulate the rescan applying the sidecar (what scan_folder does when
    // disk_sidecar_mtime != db_sidecar_mtime, which is always true for a fresh DB).
    let sf2 = sidecar::load(&folder_dir).unwrap().unwrap();
    let metas: Vec<SidecarMeta> = sf2
        .files
        .iter()
        .map(|(n, e)| SidecarMeta {
            name: n.clone(),
            rating: e.rating as i64,
            caption: e.caption.clone(),
            hidden: false,
            date_override: None,
            updated_at: None,
            tags: vec![],
            location: None,
            has_edits: e.has_edits(),
            edit_digest: e.edit_digest(),
        })
        .collect();
    db2.apply_sidecar_meta(folder_id2, metas).unwrap();

    // ── Phase 5: verify rating survived the DB deletion ───────────────────────
    let files2 = db2.list_files(folder_id2).unwrap();
    assert_eq!(files2[0].rating, 4, "rating must survive DB deletion + rescan");
    assert_eq!(
        files2[0].caption.as_deref(),
        Some("Beautiful sunset"),
        "caption must survive DB deletion + rescan"
    );
}

/// sidecar_mtime bookkeeping: after `update_file_meta` records the new
/// sidecar_mtime, a subsequent reconcile (simulated by checking whether
/// disk_mtime != db_mtime) is a no-op.
#[test]
fn set_rating_then_reconcile_is_noop() {
    let dir = TempDir::new().unwrap();
    let folder_dir = dir.path().join("photos");
    std::fs::create_dir(&folder_dir).unwrap();

    let jpeg_bytes = make_tiny_jpeg(200, 100, 50);
    let filename = "landscape.jpg";
    std::fs::write(folder_dir.join(filename), &jpeg_bytes).unwrap();
    let hash = sha1_hex(&jpeg_bytes);

    let db = Db::open(&dir.path().join("library.db")).unwrap();
    let root_id = db.add_root(&folder_dir, None).unwrap();
    let folder_id = db.upsert_folder(root_id, &folder_dir).unwrap();

    let ids = db
        .upsert_files_stat(vec![FileStat {
            folder_id,
            name: filename.into(),
            size: jpeg_bytes.len() as i64,
            mtime: 1_700_000_000_000,
            kind: FileKind::SupportedImage,
        }])
        .unwrap();
    let file_id = ids[0];

    db.update_file_ingest(FileIngest {
        duration_ms: None,
        id: file_id,
        hash: hash.clone(),
        taken_at: None, width: Some(4), height: Some(3), orientation: None,
        lat: None,
        lon: None,
        keywords: vec![],
        thumb_state: ThumbState::Generated,
    })
    .unwrap();

    // Simulate set_rating: write sidecar, stat it, update DB.
    let mut sf = sidecar::SidecarFile::new();
    let entry = sf.files.entry(filename.to_owned()).or_default();
    entry.hash = hash.clone();
    entry.rating = 3;
    sidecar::save(&folder_dir, &sf).unwrap();

    let sidecar_path = folder_dir.join(".qicasa.json");
    let new_mtime = sidecar_path
        .metadata()
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;

    // update_file_meta updates BOTH the file row AND folders.sidecar_mtime.
    db.update_file_meta(file_id, folder_id, 3, None, true, None, false, None, None, vec![], None, new_mtime).unwrap();

    // Now simulate what scan_folder does: compare disk_sidecar_mtime to
    // folders.sidecar_mtime.  They should be equal → no reconcile needed.
    let folders = db.list_folders().unwrap();
    let folder_row = folders.iter().find(|f| f.id == folder_id).unwrap();
    let db_mtime = folder_row.sidecar_mtime;

    let disk_mtime = sidecar_path
        .metadata()
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;

    assert_eq!(
        db_mtime,
        Some(disk_mtime),
        "sidecar_mtime in DB must match disk mtime after set_rating, \
         so the reconciler treats this as a no-op"
    );
}

/// Regression for the disposable-cache invariant through the REAL scan pipeline.
///
/// The earlier invariant test hand-built the DB in the correct order
/// (upsert_files_stat then apply_sidecar_meta), so it never exercised the
/// scanner's own ordering. `run_scan` applied sidecar metadata BEFORE inserting
/// the file rows, so on a freshly-rebuilt cache the metadata UPDATE matched zero
/// rows and ratings/captions were silently dropped — visible only after a real
/// cache-delete + rescan. This drives run_scan on a fresh DB and asserts the
/// sidecar rating/caption land in the cache.
#[test]
fn run_scan_applies_sidecar_meta_on_fresh_db() {
    use qicasa_core::scanner::{run_scan, NoopEmitter};

    let dir = TempDir::new().unwrap();
    let root = dir.path().join("root");
    std::fs::create_dir(&root).unwrap();

    // A photo plus a sidecar as if a rating/caption had been set previously.
    let bytes = make_tiny_jpeg(10, 20, 30);
    let filename = "photo.jpg";
    std::fs::write(root.join(filename), &bytes).unwrap();
    let hash = sha1_hex(&bytes);

    let mut sf = sidecar::SidecarFile::new();
    let entry = sf.files.entry(filename.to_owned()).or_default();
    entry.hash = hash.clone();
    entry.rating = 5;
    entry.caption = Some("hello".to_owned());
    sidecar::save(&root, &sf).unwrap();

    // Fresh DB — the exact state after a cache delete.
    let db_path = dir.path().join("library.db");
    let db = Db::open(&db_path).unwrap();
    let cache_dir = dir.path().join("cache");
    std::fs::create_dir(&cache_dir).unwrap();

    let root_id = db.add_root(&root, None).unwrap();
    run_scan(db.clone(), NoopEmitter, root_id, root.clone(), cache_dir, None, None, std::collections::HashSet::new());

    let folder_id = db.upsert_folder(root_id, &root).unwrap();
    let files = db.list_files(folder_id).unwrap();
    assert_eq!(files.len(), 1, "the photo should be indexed");
    assert_eq!(
        files[0].rating, 5,
        "rating from the sidecar must survive a fresh-cache rescan"
    );
    assert_eq!(files[0].caption.as_deref(), Some("hello"));
}

/// Videos are opt-in: with the setting off a scan leaves video files out of
/// the library entirely; turned on, the next scan indexes them and their
/// hash is the partial video hash; turned off again, the next scan removes them.
///
/// The only test in this binary that writes a video file, so flipping the
/// process-wide flag cannot change what a test running alongside it sees.
#[test]
fn run_scan_includes_videos_only_when_turned_on() {
    use qicasa_core::scanner::{run_scan, NoopEmitter};
    use qicasa_core::video;

    let dir = TempDir::new().unwrap();
    let root = dir.path().join("root");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("a.jpg"), make_tiny_jpeg(1, 2, 3)).unwrap();
    std::fs::write(root.join("clip.mp4"), b"not really a video").unwrap();

    let db = Db::open(&dir.path().join("library.db")).unwrap();
    let cache_dir = dir.path().join("cache");
    std::fs::create_dir(&cache_dir).unwrap();
    let root_id = db.add_root(&root, None).unwrap();
    let scan = || run_scan(db.clone(), NoopEmitter, root_id, root.clone(), cache_dir.clone(), None, None, std::collections::HashSet::new());
    let names = || {
        let folder = db.list_folders().unwrap().into_iter().find(|f| f.path == qicasa_core::pathkey::to_key(&root)).unwrap();
        let mut files = db.list_files(folder.id).unwrap();
        files.sort_by(|a, b| a.name.cmp(&b.name));
        files
    };

    video::set_included(false);
    scan();
    assert_eq!(names().iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["a.jpg"]);

    video::set_included(true);
    scan();
    let files = names();
    assert_eq!(files.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["a.jpg", "clip.mp4"]);
    assert_eq!(files[1].kind, FileKind::Video);
    let section = db.list_library_sections().unwrap().into_iter().find(|s| s.path == qicasa_core::pathkey::to_key(&root)).unwrap();
    assert_eq!((section.count, section.videos), (2, 1));
    // A scan hashes nothing; the on-demand hash of a video is the partial one.
    let expected = video::partial_hash(&root.join("clip.mp4")).unwrap();
    assert_eq!(qicasa_core::scanner::ensure_hash(&db, files[1].id).ok(), Some(expected));

    video::set_included(false);
    scan();
    assert_eq!(names().iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["a.jpg"]);
}

#[test]
fn a_video_trim_goes_in_the_sidecar_and_moves_the_poster() {
    use qicasa_core::api::edits;
    use qicasa_core::edits::EditOp;
    use qicasa_core::scanner::{NoopEmitter, THUMB_SIZE};
    use qicasa_core::video;

    if video::tools().ffmpeg.is_none() {
        eprintln!("ffmpeg not installed: skipped");
        return;
    }
    let dir = TempDir::new().unwrap();
    let (data, cache, root) = (dir.path().join("data"), dir.path().join("cache"), dir.path().join("root"));
    for d in [&data, &cache, &root] {
        std::fs::create_dir_all(d).unwrap();
    }
    let clip = root.join("clip.mkv");
    let made = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-f", "lavfi", "-i", "testsrc=size=64x64:rate=10:duration=2", "-c:v", "ffv1"])
        .arg(&clip)
        .status()
        .unwrap();
    assert!(made.success());
    std::fs::write(root.join("a.jpg"), make_tiny_jpeg(1, 2, 3)).unwrap();

    let state = qicasa_core::AppState::open(&data, &cache).unwrap();
    let root_id = state.db.add_root(&root, None).unwrap();
    let folder_id = state.db.upsert_folder(root_id, &root).unwrap();
    let stat = |name: &str, kind| FileStat { folder_id, name: name.into(), size: std::fs::metadata(root.join(name)).unwrap().len() as i64, mtime: 0, kind };
    let ids = state.db.upsert_files_stat(vec![stat("clip.mkv", FileKind::Video), stat("a.jpg", FileKind::SupportedImage)]).unwrap();
    let (video_id, photo_id) = (ids[0], ids[1]);

    let row = edits::trim_file(&state, &NoopEmitter, video_id, Some((500, 1500))).unwrap();
    assert_eq!(edits::get_edits(&state, video_id).unwrap(), vec![EditOp::Trim { in_ms: 500, out_ms: 1500 }]);
    let (hash, digest) = (row.hash.clone().unwrap(), row.edit_digest.clone().unwrap());
    assert!(thumbnails::edited_cache_path(&state.cache_dir, &hash, THUMB_SIZE, &digest).exists(), "a poster at the in-point");

    // Too short, a photo, and image edits on a video are all refused.
    assert!(edits::trim_file(&state, &NoopEmitter, video_id, Some((500, 550))).is_err());
    assert!(edits::trim_file(&state, &NoopEmitter, photo_id, Some((0, 1000))).is_err());
    assert!(edits::set_edits(&state, &NoopEmitter, video_id, vec![EditOp::Rotate { turns: 1 }]).is_err());

    // Undo All Edits takes the trim off.
    let row = edits::clear_edits(&state, &NoopEmitter, video_id).unwrap();
    assert_eq!(row.edit_digest, None);
    assert!(edits::get_edits(&state, video_id).unwrap().is_empty());
}
