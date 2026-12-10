use pd_storage::{Database, StorageError};
use std::path::PathBuf;

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn ffi103_writable_db_blocks_concurrent_writer_allows_reader_and_releases_on_drop() {
    let db_dir = std::env::temp_dir().join(format!("pd_v5088_write_lock_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&db_dir);
    let _guard = Dir(db_dir.clone());

    let db_rw = Database::open_or_create(&db_dir).expect("initial writable open succeeds");

    // Second concurrent writable open (e.g. CLI while app holds DB) must fail with Busy
    match Database::open_or_create(&db_dir) {
        Err(StorageError::Busy(msg)) => {
            assert!(
                msg.contains("already open for writing"),
                "unexpected Busy message: {msg}"
            );
        }
        Ok(_) => panic!("expected concurrent writable open to fail with StorageError::Busy"),
        Err(other) => panic!("expected StorageError::Busy, got {other}"),
    }

    // Read-only access (SDK/CLI inspection) must still succeed concurrently
    let db_ro = Database::open_read_only(&db_dir).expect("concurrent read-only open must succeed");
    drop(db_ro);

    // Dropping the writable handle releases `.write.lock`
    drop(db_rw);
    let db_rw2 = Database::open_or_create(&db_dir).expect("writable open succeeds after drop");
    drop(db_rw2);
}
