use super::device::{BufferMemory, GpuBuffer, VulkanDevice};
use crate::image::{SurfaceId, SurfaceKey};
use anyhow::{ensure, Result};
use ash::vk;
use std::{collections::HashMap, ptr};

/// Default persistent GPU surface pool budget (64 MiB — >5x the heaviest 86-layer scene and >3x
/// an active multi-chapter + overlay working set, bounding integrated-GPU RAM across Load cycles).
pub(super) const DEFAULT_POOL_MAX_BYTES: u64 = 64 * 1024 * 1024;
const INITIAL_POOL_BYTES: u64 = 4 * 1024 * 1024;
const MIN_POOL_WORDS: u32 = 4;

/// Lightweight counters describing GPU surface uploads and residency.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UploadStats {
    /// Total persistent surfaces uploaded (initial uploads and revision updates).
    pub surface_uploads: u64,
    /// Total pixel bytes uploaded into the persistent surface pool.
    pub surface_upload_bytes: u64,
    /// Total LRU evictions from the persistent surface pool.
    pub surface_evictions: u64,
    /// Total ephemeral (`key: None` or pool-overflow fallback) surfaces uploaded per frame.
    pub ephemeral_uploads: u64,
    /// Number of surfaces currently resident in the persistent pool.
    pub resident_surfaces: usize,
    /// Total pixel bytes currently occupied by resident surfaces in the pool.
    pub resident_bytes: u64,
}

#[derive(Clone, Copy, Debug)]
struct ResidentSurface {
    revision: u64,
    word_offset: u32,
    word_len: u32,
    width: u32,
    height: u32,
    last_used_frame: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FreeBlock {
    offset: u32,
    len: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AcquireResult {
    Hit { word_offset: u32 },
    Upload { word_offset: u32 },
}

pub(super) struct StagedCopy<'a> {
    pub(super) dst_word_offset: u32,
    pub(super) pixels: &'a [u8],
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) stride: usize,
}

pub(super) struct PoolTransfer {
    pub(super) resize_copy: Option<(vk::Buffer, u64)>,
    pub(super) staging_buffer: vk::Buffer,
    pub(super) staging_regions: Vec<vk::BufferCopy>,
    pub(super) descriptor_updated: bool,
    pub(super) _retired_buffer: Option<GpuBuffer>,
}

impl PoolTransfer {
    pub(super) fn needs_barrier(&self) -> bool {
        self.resize_copy.is_some() || !self.staging_regions.is_empty()
    }
}

/// Pure word-addressed pool allocator with coalesced free list and LRU eviction.
pub(super) struct SurfaceAllocator {
    entries: HashMap<SurfaceId, ResidentSurface>,
    free_list: Vec<FreeBlock>,
    capacity_words: u32,
    max_words: u32,
    resident_words: u64,
    surface_uploads: u64,
    surface_upload_bytes: u64,
    surface_evictions: u64,
}

impl SurfaceAllocator {
    pub(super) fn new(initial_words: u32, max_words: u32) -> Self {
        let max_words = max_words.max(MIN_POOL_WORDS);
        let capacity_words = initial_words.clamp(MIN_POOL_WORDS, max_words);
        Self {
            entries: HashMap::new(),
            free_list: vec![FreeBlock {
                offset: 0,
                len: capacity_words,
            }],
            capacity_words,
            max_words,
            resident_words: 0,
            surface_uploads: 0,
            surface_upload_bytes: 0,
            surface_evictions: 0,
        }
    }

    pub(super) fn capacity_words(&self) -> u32 {
        self.capacity_words
    }

    pub(super) fn has_resident_entries(&self) -> bool {
        !self.entries.is_empty()
    }

    pub(super) fn reset_to_capacity(&mut self, capacity_words: u32) {
        self.entries.clear();
        self.capacity_words = capacity_words;
        self.resident_words = 0;
        self.free_list.clear();
        if capacity_words > 0 {
            self.free_list.push(FreeBlock {
                offset: 0,
                len: capacity_words,
            });
        }
    }

    pub(super) fn acquire(
        &mut self,
        key: SurfaceKey,
        width: u32,
        height: u32,
        frame: u64,
    ) -> Option<AcquireResult> {
        let word_len = width.checked_mul(height)?;
        if word_len == 0 || word_len > self.max_words {
            return None;
        }
        if let Some(entry) = self.entries.get_mut(&key.id) {
            if entry.revision == key.revision && entry.width == width && entry.height == height {
                entry.last_used_frame = frame;
                return Some(AcquireResult::Hit {
                    word_offset: entry.word_offset,
                });
            }
            // Never overwrite a slot already referenced by an earlier draw in this same frame.
            if entry.last_used_frame == frame {
                return None;
            }
            if entry.word_len == word_len {
                entry.revision = key.revision;
                entry.width = width;
                entry.height = height;
                entry.last_used_frame = frame;
                self.surface_uploads += 1;
                self.surface_upload_bytes += u64::from(word_len) * 4;
                return Some(AcquireResult::Upload {
                    word_offset: entry.word_offset,
                });
            }
            let old = self.entries.remove(&key.id).unwrap();
            self.resident_words -= u64::from(old.word_len);
            self.free_range(old.word_offset, old.word_len);
        }
        let word_offset = self.allocate_slot(word_len, frame)?;
        self.entries.insert(
            key.id,
            ResidentSurface {
                revision: key.revision,
                word_offset,
                word_len,
                width,
                height,
                last_used_frame: frame,
            },
        );
        self.resident_words += u64::from(word_len);
        self.surface_uploads += 1;
        self.surface_upload_bytes += u64::from(word_len) * 4;
        Some(AcquireResult::Upload { word_offset })
    }

    fn allocate_slot(&mut self, word_len: u32, frame: u64) -> Option<u32> {
        if let Some(offset) = self.alloc_from_free_list(word_len) {
            return Some(offset);
        }
        if self.capacity_words < self.max_words {
            let tail_free = self
                .free_list
                .last()
                .filter(|b| b.offset + b.len == self.capacity_words)
                .map_or(0, |b| b.len);
            let min_cap = u64::from(self.capacity_words - tail_free) + u64::from(word_len);
            let new_cap = if min_cap <= u64::from(self.max_words) {
                min_cap
                    .next_power_of_two()
                    .clamp(u64::from(self.capacity_words), u64::from(self.max_words))
                    as u32
            } else {
                self.max_words
            };
            if new_cap > self.capacity_words {
                let old_cap = self.capacity_words;
                self.capacity_words = new_cap;
                self.free_range(old_cap, new_cap - old_cap);
                if let Some(offset) = self.alloc_from_free_list(word_len) {
                    return Some(offset);
                }
            }
        }
        loop {
            let victim_id = self
                .entries
                .iter()
                .filter(|(_, entry)| entry.last_used_frame < frame)
                .min_by_key(|(&id, entry)| (entry.last_used_frame, id.0))
                .map(|(&id, _)| id)?;
            let victim = self.entries.remove(&victim_id).unwrap();
            self.resident_words -= u64::from(victim.word_len);
            self.surface_evictions += 1;
            self.free_range(victim.word_offset, victim.word_len);
            if let Some(offset) = self.alloc_from_free_list(word_len) {
                return Some(offset);
            }
        }
    }

    fn alloc_from_free_list(&mut self, needed: u32) -> Option<u32> {
        let best_idx = self
            .free_list
            .iter()
            .enumerate()
            .filter(|(_, block)| block.len >= needed)
            .min_by_key(|(_, block)| (block.len, block.offset))
            .map(|(index, _)| index)?;
        let block = &mut self.free_list[best_idx];
        let offset = block.offset;
        if block.len == needed {
            self.free_list.remove(best_idx);
        } else {
            block.offset += needed;
            block.len -= needed;
        }
        Some(offset)
    }

    fn free_range(&mut self, offset: u32, len: u32) {
        if len == 0 {
            return;
        }
        let idx = self.free_list.partition_point(|b| b.offset < offset);
        let merge_prev =
            idx > 0 && self.free_list[idx - 1].offset + self.free_list[idx - 1].len == offset;
        let merge_next = idx < self.free_list.len() && offset + len == self.free_list[idx].offset;
        match (merge_prev, merge_next) {
            (true, true) => {
                let next_len = self.free_list[idx].len;
                self.free_list[idx - 1].len += len + next_len;
                self.free_list.remove(idx);
            }
            (true, false) => {
                self.free_list[idx - 1].len += len;
            }
            (false, true) => {
                self.free_list[idx].offset = offset;
                self.free_list[idx].len += len;
            }
            (false, false) => {
                self.free_list.insert(idx, FreeBlock { offset, len });
            }
        }
    }
}

pub(super) struct SurfacePool {
    allocator: SurfaceAllocator,
    buffer: GpuBuffer,
    gpu_capacity_words: u32,
    staging: Option<GpuBuffer>,
    ephemeral_uploads: u64,
    frame_counter: u64,
}

impl SurfacePool {
    pub(super) fn new(dev: &VulkanDevice, max_bytes: u64) -> Result<Self> {
        let storage_limit = u64::from(dev.limits.max_storage_buffer_range);
        let clamped_max = max_bytes.min(storage_limit);
        let max_words = u32::try_from(clamped_max / 4).unwrap_or(u32::MAX);
        ensure!(
            max_words >= MIN_POOL_WORDS,
            "surface pool limit is too small"
        );
        let initial_words = ((INITIAL_POOL_BYTES.min(clamped_max)) / 4) as u32;
        let allocator = SurfaceAllocator::new(initial_words, max_words);
        let gpu_capacity_words = allocator.capacity_words();
        let buffer = GpuBuffer::new(
            dev,
            u64::from(gpu_capacity_words) * 4,
            vk::BufferUsageFlags::STORAGE_BUFFER
                | vk::BufferUsageFlags::TRANSFER_DST
                | vk::BufferUsageFlags::TRANSFER_SRC,
            BufferMemory::DeviceLocal,
        )?;
        Ok(Self {
            allocator,
            buffer,
            gpu_capacity_words,
            staging: None,
            ephemeral_uploads: 0,
            frame_counter: 0,
        })
    }

    pub(super) fn buffer_handle(&self) -> vk::Buffer {
        self.buffer.handle
    }

    pub(super) fn buffer_size(&self) -> u64 {
        self.buffer.size
    }

    pub(super) fn max_bytes(&self) -> u64 {
        u64::from(self.allocator.max_words) * 4
    }

    pub(super) fn begin_frame(&mut self) -> (u64, bool) {
        self.frame_counter += 1;
        (self.frame_counter, self.allocator.has_resident_entries())
    }

    pub(super) fn acquire(
        &mut self,
        key: SurfaceKey,
        width: u32,
        height: u32,
        frame: u64,
    ) -> Option<AcquireResult> {
        self.allocator.acquire(key, width, height, frame)
    }

    pub(super) fn record_ephemeral_uploads(&mut self, count: u64) {
        self.ephemeral_uploads += count;
    }

    pub(super) fn reset_resident_state(&mut self) {
        self.allocator.reset_to_capacity(self.gpu_capacity_words);
    }

    /// Release all resident surface entries and transient staging memory (e.g. on `Reset()`).
    pub(super) fn clear_caches(&mut self) {
        self.reset_resident_state();
        self.staging = None;
    }

    pub(super) fn upload_stats(&self) -> UploadStats {
        UploadStats {
            surface_uploads: self.allocator.surface_uploads,
            surface_upload_bytes: self.allocator.surface_upload_bytes,
            surface_evictions: self.allocator.surface_evictions,
            ephemeral_uploads: self.ephemeral_uploads,
            resident_surfaces: self.allocator.entries.len(),
            resident_bytes: self.allocator.resident_words * 4,
        }
    }

    pub(super) fn prepare_gpu(
        &mut self,
        dev: &VulkanDevice,
        copies: &[StagedCopy<'_>],
        had_resident_before_frame: bool,
    ) -> Result<PoolTransfer> {
        let target_words = self.allocator.capacity_words();
        let new_buffer = if target_words > self.gpu_capacity_words {
            Some(GpuBuffer::new(
                dev,
                u64::from(target_words) * 4,
                vk::BufferUsageFlags::STORAGE_BUFFER
                    | vk::BufferUsageFlags::TRANSFER_DST
                    | vk::BufferUsageFlags::TRANSFER_SRC,
                BufferMemory::DeviceLocal,
            )?)
        } else {
            None
        };
        let mut staging_regions = Vec::with_capacity(copies.len());
        let mut staging_buffer = vk::Buffer::null();
        if !copies.is_empty() {
            let total_bytes: u64 = copies
                .iter()
                .map(|c| u64::from(c.width) * u64::from(c.height) * 4)
                .sum();
            if self
                .staging
                .as_ref()
                .is_none_or(|buf| buf.size < total_bytes)
            {
                let capacity = total_bytes.next_power_of_two();
                self.staging = Some(GpuBuffer::new(
                    dev,
                    capacity,
                    vk::BufferUsageFlags::TRANSFER_SRC,
                    BufferMemory::Upload,
                )?);
            }
            let staging = self.staging.as_ref().unwrap();
            staging_buffer = staging.handle;
            let mut src_offset = 0u64;
            unsafe {
                for copy in copies {
                    let row_bytes = copy.width as usize * 4;
                    let bytes = row_bytes * copy.height as usize;
                    let mut out = staging.mapped.add(src_offset as usize);
                    if copy.stride == row_bytes {
                        ptr::copy_nonoverlapping(copy.pixels.as_ptr(), out, bytes);
                    } else {
                        for row in 0..copy.height as usize {
                            let start = row * copy.stride;
                            ptr::copy_nonoverlapping(
                                copy.pixels.as_ptr().add(start),
                                out,
                                row_bytes,
                            );
                            out = out.add(row_bytes);
                        }
                    }
                    staging_regions.push(vk::BufferCopy {
                        src_offset,
                        dst_offset: u64::from(copy.dst_word_offset) * 4,
                        size: bytes as u64,
                    });
                    src_offset += bytes as u64;
                }
                staging.flush()?;
            }
        }
        // Commit buffer swap only after all fallible allocations and staging flushes succeed.
        let mut resize_copy = None;
        let mut retired_buffer = None;
        let mut descriptor_updated = false;
        if let Some(new_buffer) = new_buffer {
            let old_bytes = u64::from(self.gpu_capacity_words) * 4;
            let old_buffer = std::mem::replace(&mut self.buffer, new_buffer);
            self.gpu_capacity_words = target_words;
            descriptor_updated = true;
            if had_resident_before_frame {
                resize_copy = Some((old_buffer.handle, old_bytes));
                retired_buffer = Some(old_buffer);
            }
        }
        Ok(PoolTransfer {
            resize_copy,
            staging_buffer,
            staging_regions,
            descriptor_updated,
            _retired_buffer: retired_buffer,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{AcquireResult, SurfaceAllocator};
    use crate::image::{SurfaceId, SurfaceKey};

    fn assert_invariants(alloc: &SurfaceAllocator) {
        let used: u64 = alloc.entries.values().map(|e| u64::from(e.word_len)).sum();
        let free: u64 = alloc.free_list.iter().map(|b| u64::from(b.len)).sum();
        assert_eq!(used, alloc.resident_words);
        assert_eq!(used + free, u64::from(alloc.capacity_words));
        for pair in alloc.free_list.windows(2) {
            assert!(
                pair[0].offset + pair[0].len < pair[1].offset,
                "free blocks not sorted and coalesced: {:?}",
                alloc.free_list
            );
        }
    }

    #[test]
    fn allocator_reuses_slots_coalesces_free_blocks_and_evicts_lru() {
        let mut alloc = SurfaceAllocator::new(16, 32);
        let a = SurfaceId(1);
        let b = SurfaceId(2);
        let c = SurfaceId(3);
        let d = SurfaceId(4);

        // Frame 1: allocate A (8 words) and B (8 words) inside initial 16 words.
        assert_eq!(
            alloc.acquire(SurfaceKey { id: a, revision: 1 }, 4, 2, 1),
            Some(AcquireResult::Upload { word_offset: 0 })
        );
        assert_eq!(
            alloc.acquire(SurfaceKey { id: b, revision: 1 }, 4, 2, 1),
            Some(AcquireResult::Upload { word_offset: 8 })
        );
        assert_invariants(&alloc);

        // Frame 2: cache hit on A, in-place revision bump on B.
        assert_eq!(
            alloc.acquire(SurfaceKey { id: a, revision: 1 }, 4, 2, 2),
            Some(AcquireResult::Hit { word_offset: 0 })
        );
        assert_eq!(
            alloc.acquire(SurfaceKey { id: b, revision: 2 }, 4, 2, 2),
            Some(AcquireResult::Upload { word_offset: 8 })
        );
        assert_eq!(alloc.surface_uploads, 3);
        assert_eq!(alloc.surface_evictions, 0);
        assert_invariants(&alloc);

        // Frame 3: C (16 words) grows pool to max_words = 32.
        assert_eq!(
            alloc.acquire(SurfaceKey { id: c, revision: 1 }, 4, 4, 3),
            Some(AcquireResult::Upload { word_offset: 16 })
        );
        assert_eq!(alloc.capacity_words, 32);
        assert_eq!(alloc.surface_evictions, 0);
        assert_invariants(&alloc);

        // Frame 4: touch B so A (last used frame 2) is strictly oldest; D (12 words) evicts A and C?
        // Wait: B is frame 4, C is frame 3, A is frame 2. Evicting A frees 8 words (< 12),
        // then evicting C frees 16 words -> D fits in C's 16-word slot!
        assert_eq!(
            alloc.acquire(SurfaceKey { id: b, revision: 2 }, 4, 2, 4),
            Some(AcquireResult::Hit { word_offset: 8 })
        );
        assert_eq!(
            alloc.acquire(SurfaceKey { id: d, revision: 1 }, 4, 3, 4),
            Some(AcquireResult::Upload { word_offset: 16 })
        );
        assert_eq!(alloc.surface_evictions, 2);
        assert!(!alloc.entries.contains_key(&a));
        assert!(!alloc.entries.contains_key(&c));
        assert!(alloc.entries.contains_key(&b));
        assert!(alloc.entries.contains_key(&d));
        assert_invariants(&alloc);

        // Frame 5: requesting 20 words evicts B (8) and coalesces [0..8) + [8..16) = 16,
        // still < 20, so evicts D [16..28) -> coalesces with [28..32) into [0..32)!
        let e = SurfaceId(5);
        assert_eq!(
            alloc.acquire(SurfaceKey { id: e, revision: 1 }, 5, 4, 5),
            Some(AcquireResult::Upload { word_offset: 0 })
        );
        assert_eq!(alloc.free_list.len(), 1);
        assert_eq!(alloc.free_list[0].offset, 20);
        assert_eq!(alloc.free_list[0].len, 12);
        assert_invariants(&alloc);
    }

    #[test]
    fn allocator_never_evicts_or_clobbers_current_frame_surfaces() {
        let mut alloc = SurfaceAllocator::new(16, 16);
        let a = SurfaceId(10);
        let b = SurfaceId(11);
        assert_eq!(
            alloc.acquire(SurfaceKey { id: a, revision: 1 }, 4, 4, 1),
            Some(AcquireResult::Upload { word_offset: 0 })
        );
        // Same-frame conflicting revision must fall back instead of clobbering.
        assert_eq!(
            alloc.acquire(SurfaceKey { id: a, revision: 2 }, 4, 4, 1),
            None
        );
        // Same-frame overflow cannot evict A because A is used on frame 1.
        assert_eq!(
            alloc.acquire(SurfaceKey { id: b, revision: 1 }, 2, 2, 1),
            None
        );
        assert_invariants(&alloc);
    }

    #[test]
    fn reset_to_capacity_reclaims_dead_surfaces_without_growing_pool() {
        let mut alloc = SurfaceAllocator::new(16, 64);
        // Simulate 20 Reset() cycles creating fresh SurfaceIds each session.
        for cycle in 0u64..20 {
            let id_a = SurfaceId(cycle * 2 + 1);
            let id_b = SurfaceId(cycle * 2 + 2);
            let frame = cycle + 1;
            assert_eq!(
                alloc.acquire(
                    SurfaceKey {
                        id: id_a,
                        revision: 1
                    },
                    4,
                    2,
                    frame
                ),
                Some(AcquireResult::Upload { word_offset: 0 })
            );
            assert_eq!(
                alloc.acquire(
                    SurfaceKey {
                        id: id_b,
                        revision: 1
                    },
                    4,
                    2,
                    frame
                ),
                Some(AcquireResult::Upload { word_offset: 8 })
            );
            assert_eq!(alloc.capacity_words, 16);
            assert_invariants(&alloc);
            alloc.reset_to_capacity(alloc.capacity_words);
            assert!(!alloc.has_resident_entries());
            assert_eq!(alloc.resident_words, 0);
            assert_invariants(&alloc);
        }
        assert_eq!(alloc.surface_evictions, 0);
    }
}
