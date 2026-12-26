use crate::core::common::types::PageId;
use crate::core::common::OxidbError;
use crate::core::storage::engine::page::PAGE_SIZE;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, TryLockError};

pub(crate) struct BufferPoolOwnership {
    pub(crate) epoch: u64,
    pub(crate) pins: usize,
    pub(crate) dirty: usize,
}

/// One coordinated allocator must own each file. Opening a partial final
/// page fails without repairing or discarding any bytes.
pub struct DiskManager {
    /// The file handle to the database file.
    db_file: File,
    /// The ID of the next page to be allocated.
    next_page_id: PageId,
    /// Shared, constant-size coordination for one active buffer pool.
    buffer_pool_ownership: Arc<Mutex<BufferPoolOwnership>>,
    #[cfg(test)]
    pub(super) before_write: Option<Box<dyn FnOnce() + Send + Sync>>,
    #[cfg(test)]
    pub(super) before_read: Option<Box<dyn FnOnce() + Send + Sync>>,
}

impl DiskManager {
    /// Opens a database file and creates a new `DiskManager` instance
    ///
    /// If the database file doesn't exist, it will be created. The next page ID
    /// is calculated based on the existing file size.
    ///
    /// # Errors
    /// Returns `OxidbError` if:
    /// - The database file cannot be opened or created
    /// - File metadata cannot be read
    /// - File I/O operations fail
    pub fn open(db_path: PathBuf) -> Result<Self, OxidbError> {
        let db_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&db_path)
            .map_err(|e| {
                OxidbError::io_error(format!(
                    "Failed to open database file '{}': {}",
                    db_path.display(),
                    e
                ))
            })?;

        let len = db_file.metadata()?.len();
        if !len.is_multiple_of(PAGE_SIZE as u64) {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                "Incomplete final database page",
            )
            .into());
        }
        let buffer_pool_ownership =
            Arc::new(Mutex::new(BufferPoolOwnership { epoch: 0, pins: 0, dirty: 0 }));
        // Initialize lazy native mutex storage with the device. This private
        // token is not the caller's disk lock and has no competing owners.
        drop(buffer_pool_ownership.try_lock());
        Ok(Self {
            db_file,
            next_page_id: PageId(len / PAGE_SIZE as u64),
            buffer_pool_ownership,
            #[cfg(test)]
            before_write: None,
            #[cfg(test)]
            before_read: None,
        })
    }

    fn existing(&self, id: PageId) -> Result<(), OxidbError> {
        if id.0 >= self.next_page_id.0 {
            return Err(OxidbError::io_error(format!(
                "Page ID {} out of bounds (next_page_id is {})",
                id.0, self.next_page_id.0
            )));
        }
        Ok(())
    }

    fn seek_page(&mut self, id: PageId) -> Result<(), OxidbError> {
        // Both start and exclusive end must fit a signed OS file offset.
        let size = PAGE_SIZE as u64;
        let offset =
            id.0.checked_mul(size)
                .filter(|&start| start <= (i64::MAX as u64) - size)
                .ok_or_else(|| OxidbError::io_error("Page extent overflow".to_owned()))?;
        self.db_file.seek(SeekFrom::Start(offset))?;
        Ok(())
    }

    /// Claim this device for a quiescent buffer pool. The device and ownership
    /// mutexes serialize handoff against in-flight I/O and resident operations.
    pub(crate) fn claim_buffer_pool(
        &mut self,
    ) -> Result<(u64, Arc<Mutex<BufferPoolOwnership>>), OxidbError> {
        let mut ownership = self.buffer_pool_ownership.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => {
                OxidbError::LockConflict { message: "Buffer pool ownership is busy".into() }
            }
            TryLockError::Poisoned(_) => {
                OxidbError::Lock("Buffer pool ownership is poisoned".into())
            }
        })?;
        if ownership.pins != 0 || ownership.dirty != 0 {
            return Err(OxidbError::LockConflict {
                message: "Active buffer pool is not quiescent".into(),
            });
        }
        ownership.epoch = ownership.epoch.checked_add(1).ok_or_else(|| {
            OxidbError::BufferPool("Buffer pool ownership epoch exhausted".into())
        })?;
        let epoch = ownership.epoch;
        drop(ownership);
        Ok((epoch, Arc::clone(&self.buffer_pool_ownership)))
    }

    // A caller can replace the device inside the same Arc<Mutex<DiskManager>>.
    // Epochs are local to a device, so check identity under the device lock.
    pub(crate) fn for_buffer_pool(
        &mut self,
        ownership: &Arc<Mutex<BufferPoolOwnership>>,
    ) -> Result<&mut Self, OxidbError> {
        if !Arc::ptr_eq(&self.buffer_pool_ownership, ownership) {
            return Err(OxidbError::LockConflict {
                message: "Buffer pool disk manager changed".into(),
            });
        }
        Ok(self)
    }

    fn ensure_buffer_pool(&self, expected: u64) -> Result<(), OxidbError> {
        let ownership = self.buffer_pool_ownership.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => {
                OxidbError::LockConflict { message: "Buffer pool ownership is busy".into() }
            }
            TryLockError::Poisoned(_) => {
                OxidbError::Lock("Buffer pool ownership is poisoned".into())
            }
        })?;
        if ownership.epoch != expected {
            return Err(OxidbError::LockConflict {
                message: "Buffer pool ownership changed".into(),
            });
        }
        Ok(())
    }

    /// Writes a page to disk at the specified page ID
    ///
    /// # Errors
    /// Returns `OxidbError` if:
    /// - Page data length doesn't match `PAGE_SIZE`
    /// - File seek operation fails
    /// - File write operation fails
    /// - The page has not been allocated or its extent overflows
    pub fn write_page(&mut self, page_id: PageId, page_data: &[u8]) -> Result<(), OxidbError> {
        self.write_page_authorized(page_id, page_data, None)
    }

    /// Write only for the current coordinated buffer-pool owner.
    pub(crate) fn write_page_for_pool(
        &mut self,
        pool_epoch: u64,
        page_id: PageId,
        page_data: &[u8],
    ) -> Result<(), OxidbError> {
        self.write_page_authorized(page_id, page_data, Some(pool_epoch))
    }

    fn write_page_authorized(
        &mut self,
        page_id: PageId,
        page_data: &[u8],
        pool_epoch: Option<u64>,
    ) -> Result<(), OxidbError> {
        if page_data.len() != PAGE_SIZE {
            return Err(OxidbError::io_error(format!(
                "Page data length mismatch: expected {}, got {}",
                PAGE_SIZE,
                page_data.len()
            )));
        }

        self.existing(page_id)?;
        #[cfg(test)]
        if let Some(pause) = self.before_write.take() {
            pause();
        }
        if let Some(expected) = pool_epoch {
            self.ensure_buffer_pool(expected)?;
        }
        self.write_full_page(page_id, page_data)
    }

    // Only allocate_page may initialize the first unallocated ID.
    fn write_full_page(&mut self, page_id: PageId, page_data: &[u8]) -> Result<(), OxidbError> {
        self.seek_page(page_id)?;
        self.db_file.write_all(page_data).map_err(|e| {
            OxidbError::io_error(format!("Failed to write page {}: {}", page_id.0, e))
        })?;

        Ok(())
    }

    pub fn read_page(
        &mut self,
        page_id: PageId,
        page_data_buf: &mut [u8],
    ) -> Result<(), OxidbError> {
        self.read_page_authorized(page_id, page_data_buf, None)
    }

    pub(crate) fn read_page_for_pool(
        &mut self,
        pool_epoch: u64,
        page_id: PageId,
        page_data_buf: &mut [u8],
    ) -> Result<(), OxidbError> {
        self.read_page_authorized(page_id, page_data_buf, Some(pool_epoch))
    }

    fn read_page_authorized(
        &mut self,
        page_id: PageId,
        page_data_buf: &mut [u8],
        pool_epoch: Option<u64>,
    ) -> Result<(), OxidbError> {
        if page_data_buf.len() != PAGE_SIZE {
            return Err(OxidbError::io_error(format!(
                "Page data buffer length mismatch: expected {}, got {}",
                PAGE_SIZE,
                page_data_buf.len()
            )));
        }

        self.existing(page_id)?;
        self.seek_page(page_id)?;
        #[cfg(test)]
        if let Some(pause) = self.before_read.take() {
            pause();
        }
        if let Some(expected) = pool_epoch {
            self.ensure_buffer_pool(expected)?;
        }
        match self.db_file.read_exact(page_data_buf) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => Err(OxidbError::io_error(format!(
                "Unexpected EOF when reading page {}: not enough bytes",
                page_id.0
            ))),
            Err(e) => {
                Err(OxidbError::io_error(format!("Failed to read page {}: {}", page_id.0, e)))
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn swap_file_for_test(&mut self, file: File) -> File {
        std::mem::replace(&mut self.db_file, file)
    }

    pub fn allocate_page(&mut self) -> Result<PageId, OxidbError> {
        let new_page_id = self.next_page_id;
        // Do not consume an identifier when its initialization fails.
        // A partial OS write may still have reached the file; retry uses the
        // same ID and writes the complete zeroed page again.
        let next = new_page_id
            .0
            .checked_add(1)
            .ok_or_else(|| OxidbError::io_error("Page ID exhausted".to_owned()))?;
        self.write_full_page(new_page_id, &[0u8; PAGE_SIZE])?;
        self.next_page_id = PageId(next);

        Ok(new_page_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::storage::engine::page::PAGE_SIZE;
    use std::path::Path;
    use tempfile::TempDir;

    fn create_temp_db_path() -> (TempDir, PathBuf) {
        // Keep the directory reservation live while its initially absent child
        // is opened, used, and closed. Dropping a NamedTempFile first releases
        // the filename to other tests or processes before DiskManager::open.
        let dir = tempfile::tempdir().expect("Failed to create database fixture directory");
        let path = dir.path().join("disk.db");
        (dir, path)
    }

    fn write_new_fixture(path: &Path, bytes: &[u8]) {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .expect("Failed to create pre-populated fixture")
            .write_all(bytes)
            .expect("Failed to populate fixture");
    }

    #[test]
    fn test_open_new_db() {
        let (dir, db_path) = create_temp_db_path();
        assert!(!db_path.exists());

        let dm = DiskManager::open(db_path.clone()).expect("Failed to open new DiskManager");
        assert_eq!(dm.next_page_id, PageId(0));
        // Verify file exists after open
        assert!(db_path.exists());
        drop(dm);
        dir.close().expect("Failed to clean up database fixture directory");
    }

    #[test]
    fn test_open_existing_db() {
        let (dir, db_path) = create_temp_db_path();

        // Pre-populate the file to simulate existing pages
        {
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&db_path)
                .expect("Failed to open for pre-population");
            file.set_len((PAGE_SIZE * 3) as u64).expect("Failed to set file length");
            // Simulate 3 pages
        } // drop file to release lock before DiskManager::open

        let dm = DiskManager::open(db_path.clone()).expect("Failed to open existing DiskManager");
        assert_eq!(dm.next_page_id, PageId(3));
        drop(dm);
        dir.close().expect("Failed to clean up database fixture directory");
    }

    #[test]
    fn test_allocate_and_write_read_page() {
        let (dir, db_path) = create_temp_db_path();
        assert!(!db_path.exists());

        let mut dm = DiskManager::open(db_path.clone())
            .expect("Failed to open DiskManager for read/write test");

        // Allocate first page
        let page_id0 = dm.allocate_page().expect("Failed to allocate page_id0");
        assert_eq!(page_id0, PageId(0));
        assert_eq!(dm.next_page_id, PageId(1));

        // Write to first page
        let mut write_data0 = vec![0u8; PAGE_SIZE];
        for (i, byte) in write_data0.iter_mut().enumerate() {
            *byte = u8::try_from(i % 256).expect("Modulo 256 should fit in u8");
        }
        dm.write_page(page_id0, &write_data0).expect("Failed to write page_id0");

        // Read back first page
        let mut read_buf0 = vec![0u8; PAGE_SIZE];
        dm.read_page(page_id0, &mut read_buf0).expect("Failed to read page_id0");
        assert_eq!(write_data0, read_buf0);

        // Allocate second page
        let page_id1 = dm.allocate_page().expect("Failed to allocate page_id1");
        assert_eq!(page_id1, PageId(1));
        assert_eq!(dm.next_page_id, PageId(2));

        // Write to second page
        let mut write_data1 = vec![0u8; PAGE_SIZE];
        for (i, byte) in write_data1.iter_mut().enumerate() {
            *byte = u8::try_from((PAGE_SIZE - 1 - i) % 256).expect("Modulo 256 should fit in u8");
        }
        dm.write_page(page_id1, &write_data1).expect("Failed to write page_id1");

        // Read back second page
        let mut read_buf1 = vec![0u8; PAGE_SIZE];
        dm.read_page(page_id1, &mut read_buf1).expect("Failed to read page_id1");
        assert_eq!(write_data1, read_buf1);

        // Verify file size
        let metadata = dm.db_file.metadata().expect("Failed to get metadata");
        assert_eq!(metadata.len(), (PAGE_SIZE.saturating_mul(2)) as u64);

        drop(dm);
        dir.close().expect("Failed to clean up database fixture directory");
    }

    #[test]
    fn test_read_out_of_bounds_page() {
        let (dir, db_path) = create_temp_db_path();
        assert!(!db_path.exists());

        let mut dm = DiskManager::open(db_path.clone())
            .expect("Failed to open DiskManager for out-of-bounds test");
        let mut read_buf = vec![0u8; PAGE_SIZE];

        // Try to read page 0 before allocation
        let result = dm.read_page(PageId(0), &mut read_buf);
        assert!(
            matches!(result, Err(OxidbError::Io(_))),
            "Expected IO error for reading unallocated page"
        );
        if let Err(OxidbError::Io(err)) = result {
            assert!(
                err.to_string().contains("out of bounds"),
                "Error message should indicate out of bounds"
            );
        } else {
            panic!("Expected IO error for out of bounds read, got {:?}", result);
        }

        // Allocate a page
        dm.allocate_page().expect("Failed to allocate page for out-of-bounds test"); // PageId(0) allocated

        // Try to read PageId(1) which is not yet allocated but next_page_id is 1
        let result_next = dm.read_page(PageId(1), &mut read_buf);
        assert!(
            matches!(result_next, Err(OxidbError::Io(_))),
            "Expected IO error for reading page at next_page_id"
        );
        if let Err(OxidbError::Io(err)) = result_next {
            assert!(
                err.to_string().contains("out of bounds"),
                "Error message for next_page_id read should indicate out of bounds"
            );
        } else {
            panic!(
                "Expected IO error for out of bounds read of next_page_id, got {:?}",
                result_next
            );
        }
        drop(dm);
        dir.close().expect("Failed to clean up database fixture directory");
    }

    #[test]
    fn test_write_page_invalid_data_length() {
        let (dir, db_path) = create_temp_db_path();
        assert!(!db_path.exists());

        let mut dm = DiskManager::open(db_path.clone())
            .expect("Failed to open DiskManager for invalid data length test");
        let page_id =
            dm.allocate_page().expect("Failed to allocate page for invalid data length test");

        let short_data = vec![0u8; PAGE_SIZE - 1];
        let result = dm.write_page(page_id, &short_data);
        assert!(
            matches!(result, Err(OxidbError::Io(_))),
            "Expected IO error for writing short data"
        );
        if let Err(OxidbError::Io(err)) = result {
            assert!(
                err.to_string().contains("Page data length mismatch"),
                "Error message should indicate length mismatch"
            );
        } else {
            panic!("Expected IO error for short data write, got {:?}", result);
        }
        drop(dm);
        dir.close().expect("Failed to clean up database fixture directory");
    }

    #[test]
    fn test_read_page_invalid_buffer_length() {
        let (dir, db_path) = create_temp_db_path();
        assert!(!db_path.exists());

        let mut dm = DiskManager::open(db_path.clone())
            .expect("Failed to open DiskManager for invalid buffer length test");
        dm.allocate_page().expect("Failed to allocate page for invalid buffer length test"); // Allocate PageId(0)

        let mut short_buf = vec![0u8; PAGE_SIZE - 1];
        let result = dm.read_page(PageId(0), &mut short_buf);
        assert!(
            matches!(result, Err(OxidbError::Io(_))),
            "Expected IO error for reading into short buffer"
        );
        if let Err(OxidbError::Io(err)) = result {
            assert!(
                err.to_string().contains("Page data buffer length mismatch"),
                "Error message should indicate buffer length mismatch"
            );
        } else {
            panic!("Expected IO error for short data read buffer, got {:?}", result);
        }
        drop(dm);
        dir.close().expect("Failed to clean up database fixture directory");
    }
    #[test]
    fn failed_page_initialization_reuses_unconsumed_id() {
        let (dir, db_path) = create_temp_db_path();
        let mut disk = DiskManager::open(db_path.clone()).unwrap();
        assert_eq!(disk.allocate_page().unwrap(), PageId(0));
        disk.write_page(PageId(0), &[42; PAGE_SIZE]).unwrap();
        let before = std::fs::read(&db_path).unwrap();
        let original = disk.swap_file_for_test(std::fs::File::open(&db_path).unwrap());
        assert!(matches!(disk.allocate_page(), Err(OxidbError::Io(_))));
        drop(disk.swap_file_for_test(original));
        assert_eq!(std::fs::read(&db_path).unwrap(), before);
        assert_eq!(disk.next_page_id, PageId(1));
        assert_eq!(disk.allocate_page().unwrap(), PageId(1));
        assert_eq!(disk.next_page_id, PageId(2));
        let bytes = std::fs::read(&db_path).unwrap();
        assert_eq!(bytes.len(), 2 * PAGE_SIZE);
        assert_eq!(&bytes[..PAGE_SIZE], &[42; PAGE_SIZE]);
        assert_eq!(&bytes[PAGE_SIZE..], &[0; PAGE_SIZE]);
        drop(disk);
        dir.close().expect("Failed to clean up database fixture directory");
    }

    #[test]
    fn reject_unallocated_writes_before_seeking() {
        for count in [0, 1, 3] {
            let (dir, db_path) = create_temp_db_path();
            let original = vec![73; PAGE_SIZE * count];
            write_new_fixture(&db_path, &original);
            let mut disk = DiskManager::open(db_path.clone()).unwrap();
            let next = count as u64;
            for id in [next, next + 7, u64::MAX] {
                assert!(disk.write_page(PageId(id), &[11; PAGE_SIZE]).is_err());
                assert_eq!(disk.db_file.stream_position().unwrap(), 0);
                assert_eq!(disk.next_page_id, PageId(next));
                assert_eq!(std::fs::read(&db_path).unwrap(), original);
            }
            assert_eq!(disk.allocate_page().unwrap(), PageId(next));
            drop(disk);
            let mut disk = DiskManager::open(db_path.clone()).unwrap();
            assert_eq!(disk.next_page_id, PageId(next + 1));
            let mut buf = [1; PAGE_SIZE];
            disk.read_page(PageId(next), &mut buf).unwrap();
            assert_eq!(buf, [0; PAGE_SIZE]);
            assert_eq!(&std::fs::read(&db_path).unwrap()[..original.len()], original);
            drop(disk);
            dir.close().expect("Failed to clean up database fixture directory");
        }
    }

    #[test]
    fn reject_partial_tail_without_altering_the_file() {
        for len in [1, PAGE_SIZE - 1, PAGE_SIZE + 1, 3 * PAGE_SIZE - 1] {
            let (dir, db_path) = create_temp_db_path();
            let original = vec![73; len];
            write_new_fixture(&db_path, &original);
            assert!(matches!(DiskManager::open(db_path.clone()),
                Err(OxidbError::Io(e)) if e.kind() == ErrorKind::InvalidData));
            assert_eq!(std::fs::read(&db_path).unwrap(), original);
            dir.close().expect("Failed to clean up database fixture directory");
        }
    }

    #[test]
    fn unrepresentable_page_end_never_seeks_or_advances() {
        let (dir, db_path) = create_temp_db_path();
        let mut disk = DiskManager::open(db_path.clone()).unwrap();
        for id in [i64::MAX as u64 / PAGE_SIZE as u64, u64::MAX / PAGE_SIZE as u64, u64::MAX] {
            disk.next_page_id = PageId(id);
            assert!(disk.allocate_page().is_err());
            assert_eq!(disk.db_file.stream_position().unwrap(), 0);
            assert_eq!(disk.next_page_id, PageId(id));
            assert_eq!(std::fs::metadata(&db_path).unwrap().len(), 0);
        }
        drop(disk);
        dir.close().expect("Failed to clean up database fixture directory");
    }

    #[test]
    fn fixture_directories_keep_identical_child_names_independent() {
        let (existing_dir, existing_path) = create_temp_db_path();
        let (fresh_dir, fresh_path) = create_temp_db_path();
        assert_eq!(existing_path.file_name(), fresh_path.file_name());
        assert_ne!(existing_dir.path(), fresh_dir.path());
        assert!(!fresh_path.exists());

        // Interpose an existing three-page file at the same child name in a
        // different live fixture namespace, then open the absent child normally.
        let original = vec![73; 3 * PAGE_SIZE];
        write_new_fixture(&existing_path, &original);
        let existing = DiskManager::open(existing_path.clone()).unwrap();
        assert_eq!(existing.next_page_id, PageId(3));
        assert_eq!(std::fs::read(&existing_path).unwrap(), original);
        assert!(!fresh_path.exists());

        let mut fresh = DiskManager::open(fresh_path.clone()).unwrap();
        assert_eq!(fresh.allocate_page().unwrap(), PageId(0));
        fresh.write_page(PageId(0), &[42; PAGE_SIZE]).unwrap();
        assert_eq!(std::fs::read(&existing_path).unwrap(), original);
        drop(existing);
        existing_dir.close().unwrap();
        assert!(!existing_path.exists());
        let mut readback = [0; PAGE_SIZE];
        fresh.read_page(PageId(0), &mut readback).unwrap();
        assert_eq!(readback, [42; PAGE_SIZE]);
        drop(fresh);
        fresh_dir.close().unwrap();
        assert!(!fresh_path.exists());
    }
}
