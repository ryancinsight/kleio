use super::disk_manager::{BufferPoolOwnership, DiskManager};
use super::page::PAGE_SIZE; // PageId removed from here
use crate::core::common::types::PageId as CommonPageId; // Using alias to avoid conflict if super::page::PageId is different
use crate::core::common::OxidbError;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, TryLockError};

/// A page that stays in its frame until it is unpinned.
type PinnedPage = (CommonPageId, Arc<RwLock<[u8; PAGE_SIZE]>>);
// Removed use std::usize; as it's implicitly available

#[derive(Debug)]
pub struct Frame {
    page_id: Option<CommonPageId>, // Option<PageId> to represent an empty frame
    data: Arc<RwLock<[u8; PAGE_SIZE]>>, // Page data buffer
    pin_count: u32,
    is_dirty: bool,
}

impl Frame {
    fn new() -> Self {
        Self {
            page_id: None,
            data: Arc::new(RwLock::new([0u8; PAGE_SIZE])),
            pin_count: 0,
            is_dirty: false,
        }
    }

    // Helper to reset frame state
    #[allow(dead_code)] // Will be used internally by BPM
    fn reset(&mut self) {
        self.page_id = None;
        // self.data is reused, content will be overwritten by new page read
        self.pin_count = 0;
        self.is_dirty = false;
    }
}

pub struct BufferPoolManager {
    frames: Vec<Mutex<Frame>>,                // Frames in the buffer pool
    page_table: HashMap<CommonPageId, usize>, // page_id to frame_index
    free_list: VecDeque<usize>,               // List of frame indices that are free
    replacer_queue: VecDeque<usize>, // Frame indices considered for replacement (FIFO for unpinned frames)
    disk_manager: Arc<Mutex<DiskManager>>,
    disk_epoch: u64,
    ownership: Option<Arc<Mutex<BufferPoolOwnership>>>,
    owned_pins: usize,
    dirty_count: usize,
    // pool_size: usize, // Removed unused field
}

#[derive(Clone, Copy)]
enum VictimSource {
    Free,
    Replacement(usize),
}

#[derive(Clone, Copy)]
enum PageRequest {
    Existing(CommonPageId),
    New,
}

fn admission_error<T>(resource: &str, error: TryLockError<T>) -> OxidbError {
    match error {
        TryLockError::WouldBlock => {
            OxidbError::LockConflict { message: format!("Buffer pool {resource} is busy") }
        }
        TryLockError::Poisoned(_) => {
            OxidbError::Lock(format!("Buffer pool {resource} is poisoned"))
        }
    }
}

impl BufferPoolManager {
    /// Number of pages resident in this pool, pinned or unpinned.
    #[must_use]
    pub(crate) fn resident_page_count(&self) -> usize {
        self.page_table.len()
    }

    /// The first fetch, allocation or recovery attempt claims the device if
    /// the preceding pool has no pins or dirty frames. A successful claim
    /// retires that pool even if the subsequent I/O fails. Empty flushes and
    /// invalid unpins on an unused pool do not request a handoff.
    ///
    /// Resident pages belong to the originally claimed device. Replacing the
    /// device inside its mutex does not retarget them or redirect their I/O.
    pub fn new(pool_size: usize, disk_manager: Arc<Mutex<DiskManager>>) -> Self {
        let mut frames = Vec::with_capacity(pool_size);
        let mut free_list = VecDeque::with_capacity(pool_size);
        for i in 0..pool_size {
            let frame = Mutex::new(Frame::new());
            // Some targets allocate native mutex storage on first use. Pay
            // that fixed per-frame cost here, before admitting any page.
            drop(frame.try_lock());
            frames.push(frame);
            free_list.push_back(i);
        }

        Self {
            frames,
            page_table: HashMap::with_capacity(pool_size),
            free_list,
            replacer_queue: VecDeque::with_capacity(pool_size),
            disk_manager,
            disk_epoch: 0,
            ownership: None,
            owned_pins: 0,
            dirty_count: 0,
            // pool_size, // Removed unused field
        }
    }

    fn ensure_claimed(&mut self) -> Result<(), OxidbError> {
        if self.ownership.is_some() {
            return self.ensure_active();
        }
        let (epoch, ownership) = self
            .disk_manager
            .try_lock()
            .map_err(|error| admission_error("disk manager", error))?
            .claim_buffer_pool()?;
        self.disk_epoch = epoch;
        self.ownership = Some(ownership);
        Ok(())
    }

    fn ownership_handle(&self) -> Result<Arc<Mutex<BufferPoolOwnership>>, OxidbError> {
        self.ownership.as_ref().map(Arc::clone).ok_or_else(|| OxidbError::LockConflict {
            message: "Buffer pool has not claimed its disk".into(),
        })
    }

    fn lock_ownership(
        ownership: &Arc<Mutex<BufferPoolOwnership>>,
    ) -> Result<MutexGuard<'_, BufferPoolOwnership>, OxidbError> {
        ownership.try_lock().map_err(|error| admission_error("ownership", error))
    }

    // Borrow only the token for resident operations. Hold its guard through
    // pin publication so handoff cannot race the epoch check.
    fn lock_active(
        ownership: Option<&Arc<Mutex<BufferPoolOwnership>>>,
        epoch: u64,
    ) -> Result<MutexGuard<'_, BufferPoolOwnership>, OxidbError> {
        let current = Self::lock_ownership(ownership.ok_or_else(|| OxidbError::LockConflict {
            message: "Buffer pool has not claimed its disk".into(),
        })?)?;
        if current.epoch != epoch {
            return Err(OxidbError::LockConflict {
                message: "Buffer pool ownership changed".into(),
            });
        }
        Ok(current)
    }

    fn ensure_active(&self) -> Result<(), OxidbError> {
        Self::lock_active(self.ownership.as_ref(), self.disk_epoch).map(drop)
    }

    /// Apply a bounded, failure-atomic edit to an existing page. A hit
    /// borrows the mapped frame directly. No manual pin is ever exposed.
    /// On a miss the page latch and disk lock protect staged I/O while
    /// unrelated resident hits remain free to use the manager.
    pub(crate) fn edit_existing<E>(
        owner: &Mutex<Self>,
        id: CommonPageId,
        edit: impl FnOnce(&mut [u8; PAGE_SIZE]) -> Result<bool, E>,
        map_error: impl Fn(OxidbError) -> E,
    ) -> Result<(), E> {
        let lock = || owner.try_lock().map_err(|e| map_error(admission_error("manager", e)));
        let mut pool = lock()?;
        pool.ensure_claimed().map_err(&map_error)?;
        let ownership = pool.ownership_handle().map_err(&map_error)?;
        let mut ownership_guard = Self::lock_ownership(&ownership).map_err(&map_error)?;
        if ownership_guard.epoch != pool.disk_epoch {
            return Err(map_error(OxidbError::LockConflict {
                message: "Buffer pool ownership changed".into(),
            }));
        }
        if let Some(&slot) = pool.page_table.get(&id) {
            let mut frame = pool.frames[slot]
                .try_lock()
                .map_err(|e| map_error(admission_error("frame metadata", e)))?;
            let Frame { page_id, data, is_dirty, .. } = &mut *frame;
            if *page_id != Some(id) {
                return Err(map_error(OxidbError::BufferPool(
                    "Mismatched recovery mapping".into(),
                )));
            }
            let mut bytes =
                data.try_write().map_err(|e| map_error(admission_error("page data", e)))?;
            let changed = edit(&mut bytes)?;
            let became_dirty = changed && !*is_dirty;
            if became_dirty {
                ownership_guard.dirty = ownership_guard.dirty.checked_add(1).ok_or_else(|| {
                    map_error(OxidbError::BufferPool("Dirty frame count exhausted".into()))
                })?;
                *is_dirty = true;
            }
            drop(bytes);
            drop(frame);
            if became_dirty {
                pool.dirty_count = pool.dirty_count.checked_add(1).ok_or_else(|| {
                    map_error(OxidbError::BufferPool("Dirty frame count exhausted".into()))
                })?;
            }
            return Ok(());
        }
        drop(ownership_guard);
        let disk = Arc::clone(&pool.disk_manager);
        let disk_epoch = pool.disk_epoch;
        let (slot, source, frame) =
            Self::find_victim_frame(&pool.frames, &pool.free_list, &pool.replacer_queue)
                .map_err(&map_error)?;
        let old = frame.page_id;
        let mut dirty = frame.is_dirty;
        if frame.pin_count != 0
            || dirty && old.is_none()
            || old.is_none() != matches!(source, VictimSource::Free)
            || old.is_some_and(|key| pool.page_table.get(&key) != Some(&slot))
        {
            return Err(map_error(OxidbError::BufferPool("Inconsistent recovery victim".into())));
        }
        let data = Arc::clone(&frame.data);
        let bytes = data.try_write().map_err(|e| map_error(admission_error("page data", e)))?;
        drop(frame);
        drop(pool);
        let mut device_guard =
            disk.try_lock().map_err(|e| map_error(admission_error("disk manager", e)))?;
        let device = device_guard.for_buffer_pool(&ownership).map_err(&map_error)?;
        let mut staged = [0; PAGE_SIZE];
        device.read_page_for_pool(disk_epoch, id, &mut staged).map_err(&map_error)?;
        let wrote = if let (true, Some(key)) = (dirty, old) {
            device.write_page_for_pool(disk_epoch, key, &*bytes).map_err(&map_error)?;
            true
        } else {
            false
        };
        let mut pool = lock()?;
        // No operation can have replaced these latched bytes. Recheck
        // eligibility because another caller may have acquired a pin or
        // changed queue order during I/O. Never overwrite newer metadata.
        let Self {
            frames,
            free_list,
            replacer_queue,
            page_table,
            disk_manager,
            disk_epoch: current_epoch,
            ownership: current_ownership,
            owned_pins: _,
            dirty_count,
        } = &mut *pool;
        if !Arc::ptr_eq(disk_manager, &disk)
            || *current_epoch != disk_epoch
            || current_ownership.as_ref().is_none_or(|current| !Arc::ptr_eq(current, &ownership))
        {
            return Err(map_error(OxidbError::LockConflict {
                message: "Recovery owner changed during I/O".into(),
            }));
        }
        let mut ownership_guard = Self::lock_ownership(&ownership).map_err(&map_error)?;
        if ownership_guard.epoch != disk_epoch {
            return Err(map_error(OxidbError::LockConflict {
                message: "Buffer pool ownership changed".into(),
            }));
        }
        if wrote {
            let mut written = frames
                .get(slot)
                .ok_or_else(|| {
                    map_error(OxidbError::LockConflict {
                        message: "Recovery owner no longer has the victim slot".into(),
                    })
                })?
                .try_lock()
                .map_err(|e| map_error(admission_error("frame metadata", e)))?;
            if written.page_id != old
                || old.is_some_and(|key| page_table.get(&key) != Some(&slot))
                || !Arc::ptr_eq(&written.data, &data)
                || written.is_dirty != dirty
            {
                return Err(map_error(OxidbError::LockConflict {
                    message: "Recovery victim changed after writeback".into(),
                }));
            }
            written.is_dirty = false;
            ownership_guard.dirty = ownership_guard.dirty.checked_sub(1).ok_or_else(|| {
                map_error(OxidbError::BufferPool("Dirty ownership count underflow".into()))
            })?;
            *dirty_count = dirty_count.checked_sub(1).ok_or_else(|| {
                map_error(OxidbError::BufferPool("Dirty frame count underflow".into()))
            })?;
            dirty = false;
        }
        let (now, current, mut frame) =
            Self::find_victim_frame(frames, free_list, replacer_queue).map_err(&map_error)?;
        if slot != now
            || !Arc::ptr_eq(&data, &frame.data)
            || frame.page_id != old
            || frame.is_dirty != dirty
            || frame.pin_count != 0
            || page_table.contains_key(&id)
        {
            return Err(map_error(OxidbError::LockConflict {
                message: "Recovery victim changed while loading".into(),
            }));
        }
        drop(device_guard);
        // Under exclusive metadata ownership, require one atomic uniqueness
        // decision (a Weak can be upgraded between separate count probes).
        drop(bytes);
        drop(data);
        let bytes = Arc::get_mut(&mut frame.data)
            .ok_or_else(|| {
                map_error(OxidbError::LockConflict {
                    message: "Recovery victim has outstanding page handles".into(),
                })
            })?
            .get_mut()
            .map_err(|_| map_error(OxidbError::Lock("Poisoned page data".into())))?;
        let changed = edit(&mut staged)?;
        match current {
            VictimSource::Free => {
                free_list.pop_front();
            }
            VictimSource::Replacement(pos) => {
                replacer_queue.remove(pos);
            }
        }
        if let Some(key) = old {
            page_table.remove(&key);
        }
        *bytes = staged;
        frame.page_id = Some(id);
        frame.is_dirty = changed;
        if changed {
            ownership_guard.dirty = ownership_guard.dirty.checked_add(1).ok_or_else(|| {
                map_error(OxidbError::BufferPool("Dirty ownership count exhausted".into()))
            })?;
            *dirty_count = dirty_count.checked_add(1).ok_or_else(|| {
                map_error(OxidbError::BufferPool("Dirty frame count exhausted".into()))
            })?;
        }
        page_table.insert(id, slot);
        replacer_queue.push_back(slot);
        Ok(())
    }

    /// Select the first FIFO-eligible frame without changing either queue.
    /// Admission and disk I/O can fail before publication.
    fn find_victim_frame<'a>(
        frames: &'a [Mutex<Frame>],
        free_list: &VecDeque<usize>,
        replacer_queue: &VecDeque<usize>,
    ) -> Result<(usize, VictimSource, MutexGuard<'a, Frame>), OxidbError> {
        let lock = |idx: usize| {
            frames[idx].try_lock().map_err(|error| admission_error("frame metadata", error))
        };
        if let Some(&frame_idx) = free_list.front() {
            return Ok((frame_idx, VictimSource::Free, lock(frame_idx)?));
        }
        for (position, &frame_idx) in replacer_queue.iter().enumerate() {
            let frame = lock(frame_idx)?;
            if frame.pin_count == 0 {
                return Ok((frame_idx, VictimSource::Replacement(position), frame));
            }
        }
        Err(OxidbError::BufferPool("No free or unpinned frames available".into()))
    }

    /// Admit a victim's exclusive data guard before touching disk or
    /// publishing any map/queue changes. The same guard persists across
    /// dirty writeback and replacement: no read-to-write gap.
    fn install_page(&mut self, request: PageRequest) -> Result<PinnedPage, OxidbError> {
        self.ensure_claimed()?;
        let ownership = self.ownership_handle()?;
        let (frame_idx, source, mut frame) =
            Self::find_victim_frame(&self.frames, &self.free_list, &self.replacer_queue)?;
        let Frame { page_id, data, pin_count, is_dirty } = &mut *frame;
        if *pin_count != 0
            || (*is_dirty && page_id.is_none())
            || matches!(source, VictimSource::Free) != page_id.is_none()
            || page_id.is_some_and(|old| self.page_table.get(&old) != Some(&frame_idx))
        {
            return Err(OxidbError::BufferPool("Inconsistent victim frame metadata".into()));
        }
        let mut current = data.try_write().map_err(|error| admission_error("page data", error))?;
        let mut incoming = [0u8; PAGE_SIZE];

        // Disk I/O remains synchronous. The existing page-read path stages
        // incoming bytes before dirty writeback so a failed read cannot
        // publish or write back an unrelated victim.
        let mut disk_guard =
            self.disk_manager.try_lock().map_err(|error| admission_error("disk manager", error))?;
        let disk = disk_guard.for_buffer_pool(&ownership)?;
        if let PageRequest::Existing(requested) = request {
            disk.read_page_for_pool(self.disk_epoch, requested, &mut incoming)?;
        }
        let wrote_dirty = if let (true, Some(old)) = (*is_dirty, *page_id) {
            disk.write_page_for_pool(self.disk_epoch, old, &*current)?;
            true
        } else {
            false
        };
        let mut ownership_guard = Self::lock_ownership(&ownership)?;
        if ownership_guard.epoch != self.disk_epoch {
            return Err(OxidbError::LockConflict {
                message: "Buffer pool ownership changed".into(),
            });
        }
        // Acquire both guards before consuming an ID. A failed ownership
        // try_lock after allocation would strand an unpublished page.
        let new_page_id = match request {
            PageRequest::Existing(requested) => requested,
            PageRequest::New => disk.allocate_page()?,
        };
        if wrote_dirty {
            ownership_guard.dirty = ownership_guard
                .dirty
                .checked_sub(1)
                .ok_or_else(|| OxidbError::BufferPool("Dirty ownership count underflow".into()))?;
            self.dirty_count = self
                .dirty_count
                .checked_sub(1)
                .ok_or_else(|| OxidbError::BufferPool("Dirty frame count underflow".into()))?;
            *is_dirty = false;
        }
        ownership_guard.pins = ownership_guard
            .pins
            .checked_add(1)
            .ok_or_else(|| OxidbError::BufferPool("Ownership pin count exhausted".into()))?;
        self.owned_pins = self
            .owned_pins
            .checked_add(1)
            .ok_or_else(|| OxidbError::BufferPool("Ownership pin count exhausted".into()))?;
        drop(ownership_guard);
        drop(disk_guard);

        // After successful I/O, publish once while retaining the data guard.
        // The caller exclusively owns the pool, so the selected queue index
        // has not changed since discovery.
        match source {
            VictimSource::Free => {
                self.free_list.pop_front();
            }
            VictimSource::Replacement(position) => {
                self.replacer_queue.remove(position);
            }
        }
        if let Some(old) = *page_id {
            self.page_table.remove(&old);
        }
        *current = incoming;
        *page_id = Some(new_page_id);
        *pin_count = 1;
        *is_dirty = false;
        self.page_table.insert(new_page_id, frame_idx);
        drop(current);
        Ok((new_page_id, Arc::clone(data)))
    }

    /// Return a pinned page. Existing mapped pages keep the shared pin
    /// semantics; a miss returns LockConflict if the selected FIFO victim
    /// has an outstanding data guard, without mutating pool or disk.
    pub fn fetch_page(
        &mut self,
        page_id: CommonPageId,
    ) -> Result<Arc<RwLock<[u8; PAGE_SIZE]>>, OxidbError> {
        if let Some(&frame_idx) = self.page_table.get(&page_id) {
            let mut ownership_guard = Self::lock_active(self.ownership.as_ref(), self.disk_epoch)?;
            let mut frame = self.frames[frame_idx]
                .try_lock()
                .map_err(|error| admission_error("frame metadata", error))?;
            if frame.data.is_poisoned() {
                return Err(OxidbError::Lock("Buffer pool page data is poisoned".into()));
            }
            let pins = frame
                .pin_count
                .checked_add(1)
                .ok_or_else(|| OxidbError::BufferPool("Page pin count exhausted".into()))?;
            if frame.pin_count == 0 {
                if self.replacer_queue.front() == Some(&frame_idx) {
                    self.replacer_queue.pop_front();
                } else {
                    let position =
                        self.replacer_queue.iter().position(|&idx| idx == frame_idx).ok_or_else(
                            || OxidbError::BufferPool("Unpinned frame missing from FIFO".into()),
                        )?;
                    self.replacer_queue.remove(position);
                }
            }
            frame.pin_count = pins;
            ownership_guard.pins = ownership_guard
                .pins
                .checked_add(1)
                .ok_or_else(|| OxidbError::BufferPool("Ownership pin count exhausted".into()))?;
            self.owned_pins = self
                .owned_pins
                .checked_add(1)
                .ok_or_else(|| OxidbError::BufferPool("Ownership pin count exhausted".into()))?;
            return Ok(Arc::clone(&frame.data));
        }
        self.install_page(PageRequest::Existing(page_id)).map(|(_, data)| data)
    }

    /// Unpins a page in the buffer pool
    ///
    /// Decreases the pin count for the specified page. If the pin count reaches zero,
    /// the page becomes eligible for eviction.
    ///
    /// # Errors
    /// Returns `OxidbError::BufferPool` if:
    /// - Page is not found in the buffer pool
    /// - Page pin count is already zero
    pub fn unpin_page(&mut self, page_id: CommonPageId, is_dirty: bool) -> Result<(), OxidbError> {
        let Some(frame_idx) = self.page_table.get(&page_id) else {
            if self.ownership.is_some() {
                self.ensure_active()?;
            }
            return Err(OxidbError::BufferPool(format!(
                "Page {} not found in buffer pool page_table",
                page_id.0
            )));
        };
        let mut ownership_guard = Self::lock_active(self.ownership.as_ref(), self.disk_epoch)?;
        let mut frame = self.frames[*frame_idx]
            .try_lock()
            .map_err(|error| admission_error("frame metadata", error))?;

        if frame.pin_count == 0 {
            return Err(OxidbError::BufferPool(format!(
                "Page {} pin count is already zero",
                page_id.0
            )));
        }

        let remaining_owner_pins = ownership_guard
            .pins
            .checked_sub(1)
            .ok_or_else(|| OxidbError::BufferPool("Ownership pin count underflow".into()))?;
        let remaining_pool_pins = self
            .owned_pins
            .checked_sub(1)
            .ok_or_else(|| OxidbError::BufferPool("Ownership pin count underflow".into()))?;
        frame.pin_count -= 1;
        ownership_guard.pins = remaining_owner_pins;
        self.owned_pins = remaining_pool_pins;
        if is_dirty && !frame.is_dirty {
            ownership_guard.dirty = ownership_guard
                .dirty
                .checked_add(1)
                .ok_or_else(|| OxidbError::BufferPool("Dirty ownership count exhausted".into()))?;
            self.dirty_count = self
                .dirty_count
                .checked_add(1)
                .ok_or_else(|| OxidbError::BufferPool("Dirty frame count exhausted".into()))?;
            frame.is_dirty = true;
        }

        if frame.pin_count == 0 {
            // Only the last pin returns a frame to the preallocated FIFO.
            self.replacer_queue.push_back(*frame_idx);
        }
        Ok(())
    }

    /// Flush a dirty page without holding the shared manager during disk I/O.
    /// The page stays read-locked until clean status is published. Other resident
    /// pages remain accessible. A clean or absent page requires no disk access.
    ///
    /// # Errors
    /// Contention is reported immediately. If publication conflicts after the
    /// write, the page may already be on disk and a retry is safe. I/O failures
    /// never clear the dirty bit.
    pub fn flush_page_shared(owner: &Mutex<Self>, id: CommonPageId) -> Result<(), OxidbError> {
        Self::flush_shared_inner(owner, id, || {})
    }

    fn flush_shared_inner(
        owner: &Mutex<Self>,
        id: CommonPageId,
        after_write: impl FnOnce(),
    ) -> Result<(), OxidbError> {
        let lock = || owner.try_lock().map_err(|e| admission_error("manager", e));
        let pool = lock()?;
        let Some(ownership) = pool.ownership.as_ref().map(Arc::clone) else {
            return Ok(());
        };
        let ownership_guard = Self::lock_ownership(&ownership)?;
        if ownership_guard.epoch != pool.disk_epoch {
            return Err(OxidbError::LockConflict {
                message: "Buffer pool ownership changed".into(),
            });
        }
        let Some(&slot) = pool.page_table.get(&id) else {
            return Ok(());
        };
        let frame =
            pool.frames[slot].try_lock().map_err(|e| admission_error("frame metadata", e))?;
        if !frame.is_dirty {
            return Ok(());
        }
        if frame.page_id != Some(id) {
            return Err(OxidbError::BufferPool("Mismatched flush mapping".into()));
        }
        let disk = Arc::clone(&pool.disk_manager);
        let disk_epoch = pool.disk_epoch;
        let data = Arc::clone(&frame.data);
        let bytes = data.try_read().map_err(|e| admission_error("page data", e))?;
        drop(ownership_guard);
        drop(frame);
        drop(pool);
        disk.try_lock()
            .map_err(|e| admission_error("disk manager", e))?
            .for_buffer_pool(&ownership)?
            .write_page_for_pool(disk_epoch, id, &*bytes)?;
        after_write();

        // A caller may even have replaced the whole pool while I/O was in flight.
        let mut pool = lock()?;
        if !Arc::ptr_eq(&pool.disk_manager, &disk)
            || pool.disk_epoch != disk_epoch
            || pool.ownership.as_ref().is_none_or(|current| !Arc::ptr_eq(current, &ownership))
            || pool.page_table.get(&id) != Some(&slot)
        {
            return Err(OxidbError::LockConflict { message: "Flush owner changed".into() });
        }
        let mut frame =
            pool.frames[slot].try_lock().map_err(|e| admission_error("frame metadata", e))?;
        if frame.page_id != Some(id) || !Arc::ptr_eq(&frame.data, &data) {
            return Err(OxidbError::LockConflict { message: "Flush frame changed".into() });
        }
        // Another reader may have flushed the same latched bytes and published
        // first. Only the dirty-to-clean transition releases a handoff blocker.
        if !frame.is_dirty {
            return Ok(());
        }
        let mut ownership_guard = Self::lock_ownership(&ownership)?;
        if ownership_guard.epoch != disk_epoch {
            return Err(OxidbError::LockConflict {
                message: "Buffer pool ownership changed".into(),
            });
        }
        ownership_guard.dirty = ownership_guard
            .dirty
            .checked_sub(1)
            .ok_or_else(|| OxidbError::BufferPool("Dirty ownership count underflow".into()))?;
        frame.is_dirty = false;
        drop(frame);
        pool.dirty_count = pool
            .dirty_count
            .checked_sub(1)
            .ok_or_else(|| OxidbError::BufferPool("Dirty frame count underflow".into()))?;
        Ok(())
    }

    /// Flushes a specific page to disk if it's dirty
    ///
    /// Writes the page data to disk and marks it as clean. If the page is not
    /// in the buffer pool or not dirty, the operation succeeds without action.
    ///
    /// # Errors
    /// Returns `OxidbError::BufferPool` if:
    /// - Page ID in frame doesn't match expected page ID
    /// - Disk write operation fails
    ///
    /// A dirty page held by a writer returns LockConflict without clearing
    /// its dirty bit; a poisoned page lock is a distinct Lock error.
    pub fn flush_page(&mut self, page_id: CommonPageId) -> Result<(), OxidbError> {
        if self.ownership.is_none() {
            return Ok(());
        }
        self.flush_resident(page_id)
    }

    fn flush_resident(&mut self, page_id: CommonPageId) -> Result<(), OxidbError> {
        let ownership = self.ownership_handle()?;
        let ownership_guard = Self::lock_ownership(&ownership)?;
        if ownership_guard.epoch != self.disk_epoch {
            return Err(OxidbError::LockConflict {
                message: "Buffer pool ownership changed".into(),
            });
        }
        drop(ownership_guard);
        if let Some(&frame_idx) = self.page_table.get(&page_id) {
            let mut frame = self.frames[frame_idx]
                .try_lock()
                .map_err(|error| admission_error("frame metadata", error))?;

            let Frame { page_id: mapped, data, is_dirty, .. } = &mut *frame;
            if *is_dirty {
                if *mapped != Some(page_id) {
                    return Err(OxidbError::BufferPool(format!(
                        "Page ID mismatch in frame: expected {:?}, found {:?} for frame {}",
                        page_id, mapped, frame_idx
                    )));
                }
                let data_guard =
                    data.try_read().map_err(|error| admission_error("page data", error))?;
                self.disk_manager
                    .try_lock()
                    .map_err(|error| admission_error("disk manager", error))?
                    .for_buffer_pool(&ownership)?
                    .write_page_for_pool(self.disk_epoch, page_id, &*data_guard)?;
                // Publish clean status while the bytes remain read-locked.
                let mut ownership_guard = Self::lock_ownership(&ownership)?;
                if ownership_guard.epoch != self.disk_epoch {
                    return Err(OxidbError::LockConflict {
                        message: "Buffer pool ownership changed".into(),
                    });
                }
                ownership_guard.dirty = ownership_guard.dirty.checked_sub(1).ok_or_else(|| {
                    OxidbError::BufferPool("Dirty ownership count underflow".into())
                })?;
                self.dirty_count = self
                    .dirty_count
                    .checked_sub(1)
                    .ok_or_else(|| OxidbError::BufferPool("Dirty frame count underflow".into()))?;
                *is_dirty = false;
            }
        }
        // If page_id not in page_table, it's considered not in the pool or already evicted.
        // The task specifies to return Ok(()) in this case.
        Ok(())
    }

    /// Allocates a new page and returns its ID and data reference
    ///
    /// Creates a new page in the disk manager and loads it into the buffer pool.
    /// The page is returned pinned with a reference count of 1.
    ///
    /// # Errors
    /// Returns `OxidbError` if:
    /// - Page allocation in disk manager fails
    /// - Buffer admission fails (including busy/poison before disk allocation)
    ///
    /// Successful dirty writeback followed by an allocation I/O failure may
    /// still have reached disk; pool publication itself is failure-atomic.
    pub fn new_page(&mut self) -> Result<PinnedPage, OxidbError> {
        self.install_page(PageRequest::New)
    }

    pub fn flush_all_pages(&mut self) -> Result<(), OxidbError> {
        if self.ownership.is_none() {
            return Ok(());
        }
        self.ensure_active()?;
        // Walk preallocated frame metadata without allocating a page-ID list.
        for frame_idx in 0..self.frames.len() {
            let page_id = self.frames[frame_idx]
                .try_lock()
                .map_err(|error| admission_error("frame metadata", error))?
                .page_id;
            if let Some(page_id) = page_id {
                self.flush_resident(page_id)?;
            }
        }
        Ok(())
    }
}

impl Drop for BufferPoolManager {
    fn drop(&mut self) {
        if self.owned_pins == 0 && self.dirty_count == 0 {
            return;
        }
        let Some(ownership) = &self.ownership else {
            return;
        };
        let Ok(mut current) = ownership.lock() else {
            return;
        };
        if current.epoch == self.disk_epoch {
            current.pins = current.pins.saturating_sub(self.owned_pins);
            current.dirty = current.dirty.saturating_sub(self.dirty_count);
        }
    }
}

#[cfg(test)]
mod flush_tests;

#[cfg(test)]
mod ownership_tests;

#[cfg(test)]
mod tests {
    mod admission;
    use super::*;
    use crate::core::storage::engine::disk_manager::DiskManager;
    use tempfile::NamedTempFile;
    // PathBuf removed from here

    // Helper to create a BPM with a temporary DiskManager
    pub(super) fn setup_bpm(
        pool_size: usize,
    ) -> (BufferPoolManager, Arc<Mutex<DiskManager>>, NamedTempFile) {
        let temp_file = NamedTempFile::new().expect("Failed to create temp file for BPM test");
        let db_path = temp_file.path().to_path_buf();

        // It's important that the temp_file is not dropped until the test is done,
        // but DiskManager::open needs the path. So, we might need to manage its lifecycle carefully
        // or let DiskManager create/own the file for testing purposes if that's simpler.
        // For now, assuming DiskManager::open works with the path from NamedTempFile.
        // We will drop the temp_file handle at the end of the setup, DiskManager will own the File.

        let disk_manager = Arc::new(Mutex::new(DiskManager::open(db_path).unwrap()));
        let bpm = BufferPoolManager::new(pool_size, Arc::clone(&disk_manager));
        (bpm, disk_manager, temp_file)
    }

    #[test]
    fn failed_fetch_preserves_free_frame_and_dirty_victim() {
        let (mut pool, disk, _db) = setup_bpm(1);
        assert!(pool.fetch_page(CommonPageId(99)).is_err());

        let (page, data) = pool.new_page().expect("free frame survives failed read");
        data.write().unwrap()[0] = 42;
        pool.unpin_page(page, true).expect("dirty and eligible");
        drop(data);

        assert!(pool.fetch_page(CommonPageId(99)).is_err());
        let mut disk_page = [0u8; PAGE_SIZE];
        disk.lock().unwrap().read_page(page, &mut disk_page).unwrap();
        assert_eq!(disk_page[0], 0, "a failed fetch need not write an unrelated page");

        let existing = pool.fetch_page(page).expect("dirty victim stays mapped");
        assert_eq!(existing.read().unwrap()[0], 42);
        drop(existing);
        pool.unpin_page(page, false).expect("victim remains replaceable");
        pool.new_page().expect("replacement still works");
        disk.lock().unwrap().read_page(page, &mut disk_page).unwrap();
        assert_eq!(disk_page[0], 42, "successful eviction still flushes dirty data");
    }

    #[test]
    fn test_bpm_initialization() {
        const POOL_SIZE: usize = 10;
        let (bpm, _disk_manager, _temp_file) = setup_bpm(POOL_SIZE);
        assert_eq!(bpm.frames.len(), POOL_SIZE);
        assert_eq!(bpm.free_list.len(), POOL_SIZE);
        assert_eq!(bpm.page_table.len(), 0);
        assert_eq!(bpm.replacer_queue.len(), 0);
    }

    #[test]
    fn test_new_page_and_fetch() {
        const POOL_SIZE: usize = 3;
        let (mut bpm, _disk_manager, _temp_file) = setup_bpm(POOL_SIZE);

        // 1. Allocate a new page
        let (page_id0, page0_arc) = bpm.new_page().unwrap();
        assert_eq!(page_id0.0, 0);
        {
            let page0_data = page0_arc.read().unwrap();
            assert!(page0_data.iter().all(|&x| x == 0), "New page data should be zeroed");
        }
        // Frame for page_id0 should be pinned (pin_count=1)
        let frame0_idx_after_new = *bpm.page_table.get(&page_id0).unwrap();
        assert_eq!(bpm.frames[frame0_idx_after_new].lock().unwrap().pin_count, 1);
        assert_eq!(bpm.free_list.len(), POOL_SIZE - 1); // One frame used

        // 2. Fetch the same page
        let page0_fetched_arc = bpm.fetch_page(page_id0).unwrap();
        let frame0_idx_after_fetch = *bpm.page_table.get(&page_id0).unwrap();
        assert_eq!(bpm.frames[frame0_idx_after_fetch].lock().unwrap().pin_count, 2); // Pinned again
        assert!(Arc::ptr_eq(&page0_arc, &page0_fetched_arc)); // Should be the same Arc

        // 3. Unpin once
        bpm.unpin_page(page_id0, false).unwrap();
        let frame0_idx_after_unpin1 = *bpm.page_table.get(&page_id0).unwrap();
        assert_eq!(bpm.frames[frame0_idx_after_unpin1].lock().unwrap().pin_count, 1);
        assert_eq!(bpm.replacer_queue.len(), 0); // Still pinned, not in replacer

        // 4. Unpin again, making it available for replacement
        bpm.unpin_page(page_id0, true).unwrap(); // Mark dirty
        let frame0_idx_after_unpin2 = *bpm.page_table.get(&page_id0).unwrap();
        assert_eq!(bpm.frames[frame0_idx_after_unpin2].lock().unwrap().pin_count, 0);
        assert!(bpm.frames[frame0_idx_after_unpin2].lock().unwrap().is_dirty);
        assert_eq!(bpm.replacer_queue.len(), 1);
        assert_eq!(bpm.replacer_queue.front().unwrap(), &frame0_idx_after_unpin2);
    }

    #[test]
    fn test_page_replacement_fifo() {
        const POOL_SIZE: usize = 2;
        let (mut bpm, disk_manager_arc, _temp_file) = setup_bpm(POOL_SIZE);

        // Allocate page0
        let (page_id0, _page0_arc) = bpm.new_page().unwrap(); // pin_count = 1
        bpm.unpin_page(page_id0, false).unwrap(); // pin_count = 0, page_id0 in replacer

        // Allocate page1
        let (page_id1, _page1_arc) = bpm.new_page().unwrap(); // pin_count = 1
        bpm.unpin_page(page_id1, true).unwrap(); // pin_count = 0, page_id1 in replacer (dirty)

        // Pool is full (page0, page1), both unpinned. page_id0 is FIFO victim.
        // Replacer: [frame_for_page0, frame_for_page1]

        // Allocate page2, this should evict page0
        let (page_id2, page2_arc) = bpm.new_page().unwrap(); // pin_count = 1 for page2

        assert!(bpm.page_table.contains_key(&page_id1));
        assert!(bpm.page_table.contains_key(&page_id2));
        assert!(!bpm.page_table.contains_key(&page_id0), "Page0 should have been evicted");
        assert_eq!(bpm.free_list.len(), 0);
        assert_eq!(bpm.replacer_queue.len(), 1); // Only frame for page1 should be in replacer (page2 is pinned)

        // Verify page0 (not dirty) was not written to disk (implicitly, as it wasn't marked dirty)
        // Verify page1 (dirty) would be written if it was chosen as victim.
        // Here, page0 was victim. Let's check page2 data.
        {
            let page2_data = page2_arc.read().unwrap();
            assert!(page2_data.iter().all(|&x| x == 0), "New page data should be zeroed");
        }

        // Now, let page_id1 be the victim. page_id1 was dirty.
        // Unpin page_id2
        bpm.unpin_page(page_id2, false).unwrap(); // Replacer: [frame_for_page1, frame_for_page2]

        // Allocate page3, this should evict page1 (which was dirty)
        let (_page_id3, _page3_arc) = bpm.new_page().unwrap();
        assert!(!bpm.page_table.contains_key(&page_id1), "Page1 should have been evicted");

        // Verify page1 was flushed to disk
        let mut dm = disk_manager_arc.lock().unwrap();
        let mut page1_data_from_disk = [0u8; PAGE_SIZE];
        dm.read_page(page_id1, &mut page1_data_from_disk).unwrap();
        // The original page1 was created by new_page, so it was zeroed.
        // It was then unpinned with is_dirty = true.
        // So, its content on disk should be what it was when it became dirty.
        // If we had modified it, we'd check for that pattern. Since it was just new_page -> unpin(dirty),
        // its data in the frame was [0; PAGE_SIZE]. So disk should have [0; PAGE_SIZE].
        assert!(page1_data_from_disk.iter().all(|&x| x == 0));
    }

    #[test]
    fn test_flush_page() {
        const POOL_SIZE: usize = 1;
        let (mut bpm, disk_manager_arc, _temp_file) = setup_bpm(POOL_SIZE);

        // New page, pin_count = 1
        let (page_id, page_arc) = bpm.new_page().unwrap();

        // Modify page data
        {
            let mut page_data = page_arc.write().unwrap();
            page_data[0] = 100;
        }

        // Unpin and mark dirty
        bpm.unpin_page(page_id, true).unwrap();
        let frame_idx = *bpm.page_table.get(&page_id).unwrap();
        assert!(bpm.frames[frame_idx].lock().unwrap().is_dirty);

        // Flush page
        bpm.flush_page(page_id).unwrap();
        assert!(
            !bpm.frames[frame_idx].lock().unwrap().is_dirty,
            "Page should not be dirty after flush"
        );

        // Verify data on disk
        let mut dm = disk_manager_arc.lock().unwrap();
        let mut page_data_from_disk = [0u8; PAGE_SIZE];
        dm.read_page(page_id, &mut page_data_from_disk).unwrap();
        assert_eq!(page_data_from_disk[0], 100);
    }

    #[test]
    fn test_flush_all_pages() {
        const POOL_SIZE: usize = 2;
        let (mut bpm, _disk_manager_arc, _temp_file) = setup_bpm(POOL_SIZE);

        let (p0, p0_arc) = bpm.new_page().unwrap();
        {
            p0_arc.write().unwrap()[0] = 1;
        }
        bpm.unpin_page(p0, true).unwrap(); // dirty

        let (p1, p1_arc) = bpm.new_page().unwrap();
        {
            p1_arc.write().unwrap()[0] = 2;
        }
        bpm.unpin_page(p1, true).unwrap(); // dirty

        bpm.flush_all_pages().unwrap();

        let f0_idx = *bpm.page_table.get(&p0).unwrap();
        let f1_idx = *bpm.page_table.get(&p1).unwrap();
        assert!(!bpm.frames[f0_idx].lock().unwrap().is_dirty);
        assert!(!bpm.frames[f1_idx].lock().unwrap().is_dirty);
    }

    #[test]
    fn test_pin_count_limits_replacement() {
        const POOL_SIZE: usize = 1;
        let (mut bpm, _disk_manager_arc, _temp_file) = setup_bpm(POOL_SIZE);

        let (_page_id0, _page0_arc) = bpm.new_page().unwrap(); // Pinned (count=1)
                                                               // Pool is full, page0 is pinned.

        let result = bpm.new_page(); // Should fail as no frame can be victimized
        assert!(matches!(result, Err(OxidbError::BufferPool(_))));
        if let Err(OxidbError::BufferPool(msg)) = result {
            assert!(msg.contains("No free or unpinned frames available"));
        } else {
            panic!("Expected BufferPool error");
        }
    }

    #[test]
    fn test_unpin_non_existent_page() {
        let (mut bpm, _disk_manager, _temp_file) = setup_bpm(1);
        let result = bpm.unpin_page(CommonPageId(0), false);
        assert!(matches!(result, Err(OxidbError::BufferPool(_))));
    }

    #[test]
    fn test_unpin_already_zero_pin_count() {
        let (mut bpm, _disk_manager, _temp_file) = setup_bpm(1);
        let (page_id, _) = bpm.new_page().unwrap();
        bpm.unpin_page(page_id, false).unwrap(); // pin_count is now 0
        let result = bpm.unpin_page(page_id, false); // unpin again
        assert!(matches!(result, Err(OxidbError::BufferPool(_))));
        if let Err(OxidbError::BufferPool(msg)) = result {
            assert!(msg.contains("pin count is already zero"));
        } else {
            panic!("Expected BufferPool error");
        }
    }
}
