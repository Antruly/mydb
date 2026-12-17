//! Optional projections for streaming scans of large heaps.
//! Entries belong to the buffer pool. They contain physical rows, never
//! visibility decisions, predicate results or decoded SQL values.
use super::*;
use crate::engine::executor::mem_budget::ControlledMemoryCharge;
mod spill;
pub(super) use spill::ProjectionScratch;

// Amortize the dictionary and row template over up to 1 MiB of source
// pages. Reads and integrity checks remain page-granular. The builder
// holds at most one charged partial block per active scan.
pub(super) const PAGES: usize = 64;
const WIDTH: usize = 128;
const TEXT: usize = 32;
const SHARDS: usize = 32;
const DICT: usize = 256;

type Key = (u64, u64);
type Entries = BTreeMap<Key, Arc<Block>>;

#[derive(Default)]
pub(super) struct ScanCache {
    shards: [parking_lot::Mutex<Entries>; SHARDS],
    // Group writes by file, not by page, so a single inexpensive stamp
    // protects a whole pread. Collisions only reject a concurrent fill.
    epochs: [CachePadded<AtomicU64>; SHARDS],
    reset: AtomicU64,
    sweep: AtomicUsize,
    used: AtomicUsize,
    spill: spill::SpillCache,
}

struct Block {
    file: Arc<BufferPageFileKey>,
    header: RowHeader,
    last_used: AtomicU64,
    ends: [usize; PAGES],
    // The common part of the value section, followed by the positions
    // where bytes vary. This also keeps nullable cells and DECIMAL exact.
    template: [u8; WIDTH],
    positions: Box<[u8]>,
    fixed_end: usize,
    covered_vars: usize,
    dictionary: Box<[[u8; TEXT]]>,
    rows: RowBytes,
    charge: ControlledMemoryCharge,
}

enum RowBytes {
    Memory(Box<[u8]>),
    Spilled {
        data: spill::SpilledRows,
        checksums: [u32; PAGES],
        valid: AtomicBool,
    },
}

/// Preserve only one incomplete physical block between adjacent morsels.
/// Range gaps, a different heap, or any write epoch change discard it.
#[derive(Default)]
pub(super) struct ProjectionBuilder {
    bytes: Vec<u8>,
    identity: Option<(Arc<BufferPageFileKey>, u64, (u64, u64))>,
    charge: Option<ControlledMemoryCharge>,
}

impl ProjectionBuilder {
    pub(super) fn remember(
        &mut self,
        heap: &HeapFile,
        cache: &ScanCache,
        mut page: u64,
        mut bytes: &[u8],
        stamp: (u64, u64),
    ) {
        if self.identity.as_ref().is_none_or(|(file, first, epoch)| {
            !Arc::ptr_eq(file, &heap.file_key)
                || *epoch != stamp
                || first + (self.bytes.len() / PAGE_SIZE) as u64 != page
        }) {
            self.identity = None;
            self.bytes.clear();
        }
        while !bytes.is_empty() {
            if let Some((_, first, _)) = &self.identity {
                let take = bytes.len().min(PAGES * PAGE_SIZE - self.bytes.len());
                self.bytes.extend_from_slice(&bytes[..take]);
                page += (take / PAGE_SIZE) as u64;
                bytes = &bytes[take..];
                if self.bytes.len() == PAGES * PAGE_SIZE {
                    cache.remember(heap, *first, &self.bytes, stamp);
                    self.bytes.clear();
                    self.identity = None;
                }
                continue;
            }
            let skip = (PAGES - page as usize % PAGES) % PAGES;
            if skip != 0 {
                let take = (skip * PAGE_SIZE).min(bytes.len());
                page += (take / PAGE_SIZE) as u64;
                bytes = &bytes[take..];
                continue;
            }
            let complete = bytes.len() / (PAGES * PAGE_SIZE) * (PAGES * PAGE_SIZE);
            if complete != 0 {
                cache.remember(heap, page, &bytes[..complete], stamp);
                page += (complete / PAGE_SIZE) as u64;
                bytes = &bytes[complete..];
                continue;
            }
            if cache.lookup(heap, page, 0).is_some() {
                return;
            }
            if self.charge.is_none() {
                use crate::engine::executor::mem_budget::ControlledMemoryCategory;
                let Some(charge) = ControlledMemoryCharge::try_new_optional(
                    ControlledMemoryCategory::StorageScratch,
                    PAGES * PAGE_SIZE,
                ) else {
                    return;
                };
                if self.bytes.try_reserve_exact(PAGES * PAGE_SIZE).is_err() {
                    return;
                }
                self.charge = Some(charge);
            }
            self.bytes.extend_from_slice(bytes);
            self.identity = Some((heap.file_key.clone(), page, stamp));
            return;
        }
    }
}

fn key(file: &BufferPageFileKey, page: u64) -> Key {
    (file.hash, page / PAGES as u64)
}

impl ScanCache {
    pub(super) fn with_spill_root(root: &Path) -> Self {
        Self {
            spill: spill::SpillCache::new(root),
            ..Self::default()
        }
    }
    #[cfg(test)]
    pub(super) fn is_spilled(&self, heap: &HeapFile, page: u64) -> bool {
        self.lookup(heap, page, 0)
            .is_some_and(|block| matches!(block.rows, RowBytes::Spilled { .. }))
    }
    #[cfg(test)]
    pub(super) fn damage_spilled_page(&self, heap: &HeapFile, page: u64) {
        let block = self.lookup(heap, page, 0).unwrap();
        let RowBytes::Spilled { data, .. } = &block.rows else {
            panic!("expected spilled block");
        };
        let stride = block.positions.len() + usize::from(block.covered_vars > 0);
        data.damage(block.page_rows(page).start * stride);
    }
    fn shard(&self, k: Key) -> &parking_lot::Mutex<Entries> {
        &self.shards[((k.0 ^ k.1) as usize) % SHARDS]
    }

    fn epoch(&self, file: &BufferPageFileKey) -> &AtomicU64 {
        &self.epochs[file.hash as usize % SHARDS]
    }

    pub(super) fn stamp(&self, file: &BufferPageFileKey) -> (u64, u64) {
        let epoch = self.epoch(file);
        if epoch.load(Ordering::Acquire) == 0 {
            let _ = epoch.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire);
        }
        (
            epoch.load(Ordering::Acquire),
            self.reset.load(Ordering::Acquire),
        )
    }

    // Called under the frame write latch or the admission shard. Never
    // hold a cache lock over a pool lookup, IO, allocation admission or
    // a visitor. A racing reader can only retain an immutable old image.
    fn invalidate(&self, page: &PageKey) {
        let epoch = self.epoch(&page.file);
        if epoch.load(Ordering::Acquire) == 0 {
            return;
        }
        let k = key(&page.file, page.page_id);
        let mut entries = self.shard(k).lock();
        epoch.fetch_add(1, Ordering::Release);
        let old = entries.remove(&k);
        if let Some(old) = &old {
            self.used.fetch_sub(old.charge.bytes(), Ordering::Relaxed);
        }
        drop(entries);
        drop(old);
    }

    pub(super) fn discard(&self, path: &Path) {
        for shard in &self.shards {
            self.reset.fetch_add(1, Ordering::Release);
            loop {
                let mut entries = shard.lock();
                let Some(key) = entries
                    .iter()
                    .find_map(|(key, block)| (block.file.path == path).then_some(*key))
                else {
                    break;
                };
                let old = entries.remove(&key).expect("entry found under lock");
                self.used.fetch_sub(old.charge.bytes(), Ordering::Relaxed);
                drop(entries);
                drop(old);
            }
        }
        self.spill.reap();
    }

    // Under raw page pressure, sample one end of one shard. Repeated
    // analytical queries retain their compact working set, while a change
    // of workload can reclaim it without a full-cache walk under a latch.
    fn age_one(&self, now: u64) -> bool {
        const IDLE_US: u64 = 60_000_000;
        if self.used.load(Ordering::Relaxed) == 0 {
            return false;
        }
        let pos = self.sweep.fetch_add(1, Ordering::Relaxed);
        let Some(mut shard) = self.shards[pos % SHARDS].try_lock() else {
            return false;
        };
        let Some(entry) = (if (pos / SHARDS).is_multiple_of(2) {
            shard.first_entry()
        } else {
            shard.last_entry()
        }) else {
            return false;
        };
        if now.saturating_sub(entry.get().last_used.load(Ordering::Relaxed)) < IDLE_US {
            return false;
        }
        let block = entry.remove();
        self.used.fetch_sub(block.charge.bytes(), Ordering::Relaxed);
        drop(shard);
        drop(block);
        true
    }

    pub(super) fn reclaim(&self, mut bytes: usize) -> bool {
        let all = bytes == usize::MAX;
        if bytes == usize::MAX {
            self.reset.fetch_add(1, Ordering::Release);
        }
        if self.used.load(Ordering::Relaxed) == 0 {
            if all {
                self.spill.reap();
            }
            return false;
        }
        let mut released = false;
        for shard in &self.shards {
            while bytes > 0 {
                let mut entries = shard.lock();
                let Some((_, old)) = entries.pop_first() else {
                    break;
                };
                self.used.fetch_sub(old.charge.bytes(), Ordering::Relaxed);
                bytes = bytes.saturating_sub(old.charge.bytes());
                released = true;
                drop(entries);
                drop(old);
            }
            if bytes == 0 {
                break;
            }
        }
        if all {
            self.spill.reap();
        }
        released
    }

    fn lookup(&self, heap: &HeapFile, page: u64, required: usize) -> Option<Arc<Block>> {
        let file = &heap.file_key;
        let k = key(file, page);
        let entries = self.shard(k).lock();
        let block = entries.get(&k)?;
        if matches!(&block.rows, RowBytes::Spilled { valid, .. } if !valid.load(Ordering::Acquire))
        {
            return None;
        }
        // Require the same open heap, including its immutable codec.
        (Arc::ptr_eq(&block.file, file) && required <= block.covered_vars).then(|| {
            block
                .last_used
                .store(heap.buffer_pool.now_us(), Ordering::Relaxed);
            Arc::clone(block)
        })
    }

    pub(super) fn remember(&self, heap: &HeapFile, start: u64, bytes: &[u8], stamp: (u64, u64)) {
        let cap = (heap.buffer_pool.capacity_pages() as usize).saturating_mul(PAGE_SIZE) / 2;
        let skip = (PAGES - start as usize % PAGES) % PAGES;
        let Some(full) = bytes.get(skip * PAGE_SIZE..) else {
            return;
        };
        for (i, pages) in full.chunks_exact(PAGES * PAGE_SIZE).enumerate() {
            let first = start + (skip + i * PAGES) as u64;
            let k = key(&heap.file_key, first);
            if self.stamp(&heap.file_key) != stamp || self.used.load(Ordering::Relaxed) >= cap {
                return;
            }
            if self.lookup(heap, first, 0).is_some() {
                continue;
            }
            let Some(mut block) = Block::encode(heap, pages) else {
                continue;
            };
            // An oversized heap cannot keep its compact image in RAM. Spill
            // immutable row bytes while retaining only governed lookup and
            // layout metadata. Both tiers share the same invalidation epoch.
            if heap.page_count_relaxed() > heap.buffer_pool.capacity_pages().saturating_mul(2) {
                block.spill(&self.spill, cap.saturating_mul(32) as u64);
            }
            let mut entries = self.shard(k).lock();
            if self.stamp(&heap.file_key) != stamp {
                return;
            }
            let n = block.charge.bytes();
            if self
                .used
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                    used.checked_add(n).filter(|&total| total <= cap)
                })
                .is_err()
            {
                return;
            }
            let old = entries.insert(k, Arc::new(block));
            if let Some(old) = &old {
                self.used.fetch_sub(old.charge.bytes(), Ordering::Relaxed);
            }
            drop(entries);
            drop(old);
        }
    }
}

impl BufferPool {
    pub(super) fn invalidate_scan_block(&self, page: &PageKey) {
        if matches!(page.file.kind, BufferPageFileKind::Heap { .. }) {
            if let Some(cache) = self.scan_cache.get() {
                cache.invalidate(page);
            }
        }
    }

    pub(super) fn age_scan_block(&self) -> bool {
        self.scan_cache
            .get()
            .is_some_and(|cache| cache.age_one(self.now_us()))
    }

    pub(super) fn release_scan_blocks(&self, bytes: usize) -> bool {
        bytes != 0
            && self
                .scan_cache
                .get()
                .is_some_and(|cache| cache.reclaim(bytes))
    }
}

impl Block {
    // Only called after validation and successful iteration of every page.
    // Require dense rows, a single header and the complete active layout.
    // Mixed versions, overflow, forwarding, holes and older layouts all
    // retain the authoritative scan path.
    fn encode(heap: &HeapFile, bytes: &[u8]) -> Option<Self> {
        let layout = heap.codec.active_layout();
        let count = layout.columns.len();
        let vars = layout.value_layout.var_count;
        let dir = 1 + count.div_ceil(8) + layout.value_layout.fixed_len;
        let end = dir + 2 * vars;
        if count >= 128 || end > WIDTH || layout.layout_id >= 128 {
            return None;
        }
        let mut ends = [0; PAGES];
        let mut total = 0;
        for (i, page) in bytes.chunks_exact(PAGE_SIZE).enumerate() {
            if read_u32(page, 0) != HEAP_PAGE_MAGIC {
                return None;
            }
            total += read_u16(page, 20) as usize;
            ends[i] = total;
        }
        if total < PAGES {
            return None;
        }
        // Scratch is bounded by the slot count. Reserve before allocating
        // even for a block that later turns out to be incompressible.
        let _scratch = ControlledMemoryCharge::try_buffer_page(total * 16 + DICT * 96, false)?;
        let mut bodies = Vec::with_capacity(total);
        let mut common = None;
        let mut template = [0; WIDTH];
        let mut changes = [0u8; WIDTH];
        let mut covered = vars;
        for page in bytes.chunks_exact(PAGE_SIZE) {
            let view = HeapPageView::from_validated(page);
            for slot in 0..view.slot_count {
                let payload = view.payload(slot).ok()??;
                if payload.first() != Some(&MVCC_ROW_VERSION) {
                    return None;
                }
                let (header, pos, external) = peek_mvcc_header(payload)?;
                if external
                    || header.flags != 0
                    || header.undo_ptr.is_some()
                    || payload.get(pos) != Some(&(layout.layout_id as u8))
                {
                    return None;
                }
                let body = payload.get(pos + 1..)?;
                if body.len() < end || body[0] as usize != count {
                    return None;
                }
                if common.is_none() {
                    common = Some(header);
                    template[..end].copy_from_slice(&body[..end]);
                }
                if common != Some(header) {
                    return None;
                }
                for j in 0..end {
                    changes[j] |= template[j] ^ body[j];
                }
                let mut prev = 0;
                for j in 0..covered {
                    let stop = read_u16(body, dir + 2 * j) as usize;
                    if stop < prev || stop > body.len() - end {
                        return None;
                    }
                    if stop > TEXT {
                        covered = j;
                        break;
                    }
                    prev = stop;
                }
                bodies.push(body);
            }
        }
        // Keep the longest low-cardinality leading string prefix. Dictionary
        // equality is bytewise, independent of SQL character set/collation.
        let mut dict = hashbrown::HashMap::<&[u8], u8, ahash::RandomState>::default();
        while covered > 0 {
            dict.clear();
            for body in &bodies {
                let len = read_u16(body, dir + 2 * (covered - 1)) as usize;
                let value = &body[end..end + len];
                let next = dict.len();
                dict.entry(value).or_insert(next as u8);
                if dict.len() > DICT {
                    break;
                }
            }
            if dict.len() <= DICT {
                break;
            }
            covered -= 1;
        }
        if covered == 0 {
            dict.clear();
        }
        let prefix = dir + 2 * covered;
        let varying = changes[..prefix].iter().filter(|&&b| b != 0).count();
        let stride = varying + usize::from(covered > 0);
        let size = total * stride + dict.len() * TEXT + varying + std::mem::size_of::<Self>() + 256;
        if size >= bytes.len() / 2 {
            return None;
        }
        let charge = ControlledMemoryCharge::try_buffer_page(size, false)?;
        let mut dictionary = vec![[0; TEXT]; dict.len()].into_boxed_slice();
        for (&value, &code) in &dict {
            dictionary[code as usize][..value.len()].copy_from_slice(value);
        }
        let positions = (0..prefix)
            .filter(|&i| changes[i] != 0)
            .map(|i| i as u8)
            .collect::<Box<[_]>>();
        let mut rows = Vec::with_capacity(total * stride);
        for body in bodies {
            for &p in positions.iter() {
                rows.push(body[p as usize]);
            }
            if covered > 0 {
                let len = read_u16(body, dir + 2 * (covered - 1)) as usize;
                rows.push(dict[&body[end..end + len]]);
            }
        }
        Some(Self {
            file: heap.file_key.clone(),
            last_used: AtomicU64::new(heap.buffer_pool.now_us()),
            header: common?,
            ends,
            template,
            positions,
            fixed_end: end,
            covered_vars: covered,
            dictionary,
            rows: RowBytes::Memory(rows.into_boxed_slice()),
            charge,
        })
    }

    #[inline]
    fn expand(&self, data: &[u8], body: &mut [u8; WIDTH + TEXT]) {
        for (&pos, &value) in self.positions.iter().zip(data) {
            body[pos as usize] = value;
        }
        if self.covered_vars > 0 {
            let code = data[self.positions.len()];
            body[self.fixed_end..self.fixed_end + TEXT]
                .copy_from_slice(&self.dictionary[code as usize]);
        }
    }

    fn spill(&mut self, cache: &spill::SpillCache, limit: u64) {
        let RowBytes::Memory(bytes) = &self.rows else {
            return;
        };
        if bytes.is_empty() {
            return;
        }
        let Some(data) = cache.store(self.file.hash, bytes, limit) else {
            return;
        };
        let stride = self.positions.len() + usize::from(self.covered_vars > 0);
        let mut checksums = [0; PAGES];
        let mut start = 0;
        for (index, &end) in self.ends.iter().enumerate() {
            checksums[index] = crc32fast::hash(&bytes[start * stride..end * stride]);
            start = end;
        }
        let length = bytes.len();
        self.rows = RowBytes::Spilled {
            data,
            checksums,
            valid: AtomicBool::new(true),
        };
        self.charge.shrink(length);
    }

    fn read_rows<'a>(
        &'a self,
        lo: u64,
        hi: u64,
        scratch: &'a mut ProjectionScratch,
    ) -> Option<(usize, &'a [u8])> {
        let stride = self.positions.len() + usize::from(self.covered_vars > 0);
        let first = self.page_rows(lo).start;
        let last = self.page_rows(hi - 1).end;
        let range = first * stride..last * stride;
        match &self.rows {
            RowBytes::Memory(bytes) => Some((first, &bytes[range])),
            RowBytes::Spilled {
                data,
                checksums,
                valid,
            } => {
                let Some(bytes) = data.read(range, scratch) else {
                    // Admission refusal need not retire valid backing. A later
                    // query with headroom may use the same immutable bytes.
                    return None;
                };
                // Verify every requested page before invoking any visitor.
                // Damaged optional state falls back to authoritative pages.
                for page in lo..hi {
                    let rows = self.page_rows(page);
                    if crc32fast::hash(
                        &bytes[(rows.start - first) * stride..(rows.end - first) * stride],
                    ) != checksums[page as usize % PAGES]
                    {
                        valid.store(false, Ordering::Release);
                        return None;
                    }
                }
                Some((first, bytes))
            }
        }
    }

    fn page_rows(&self, page_id: u64) -> std::ops::Range<usize> {
        let p = page_id as usize % PAGES;
        (if p == 0 { 0 } else { self.ends[p - 1] })..self.ends[p]
    }

    fn visit<F>(
        &self,
        heap: &HeapFile,
        plan: &RowDecodePlan,
        lo: u64,
        hi: u64,
        scratch: &mut ProjectionScratch,
        visit: &mut F,
    ) -> Result<Option<bool>, QueryError>
    where
        F: FnMut(PayloadMvccStoredRow<'_>) -> Result<bool, QueryError>,
    {
        let Some((first, bytes)) = self.read_rows(lo, hi, scratch) else {
            return Ok(None);
        };
        let mut body = [0u8; WIDTH + TEXT];
        body[..WIDTH].copy_from_slice(&self.template);
        let stride = self.positions.len() + usize::from(self.covered_vars > 0);
        for page_id in lo..hi {
            let rows = self.page_rows(page_id);
            let start = rows.start;
            for row in rows {
                let offset = (row - first) * stride;
                self.expand(&bytes[offset..offset + stride], &mut body);
                if visit(PayloadMvccStoredRow {
                    row_id: RowId {
                        page_id: page_id as u32,
                        slot_id: (row - start) as u16,
                    },
                    header: self.header,
                    payload: &body,
                    body_offset: 0,
                    layout_id: heap.codec.active_layout_id,
                    has_external: false,
                    plan,
                    codec: &heap.codec,
                })? {
                    return Ok(Some(true));
                }
            }
        }
        Ok(Some(false))
    }
}

impl HeapFile {
    pub(super) fn projection_cache(&self) -> Option<&ScanCache> {
        let pages = self.page_count_relaxed();
        if self.remote.is_some()
            || pages < 1024
            || pages < self.buffer_pool.capacity_pages() / 4
            || self.durability() == DurabilityMode::Memory
            || self.codec.layouts.is_empty()
        {
            return None;
        }
        Some(self.buffer_pool.scan_cache.get_or_init(ScanCache::default))
    }

    fn required_prefix(&self, columns: &[usize], outputs: &[usize]) -> Option<usize> {
        let layout = self.codec.active_layout();
        if layout.columns.len() >= WIDTH {
            return None;
        }
        let mut required = 0;
        for &col in columns.iter().chain(outputs) {
            let index = layout.columns.iter().position(|c| c.column_index == col)?;
            if let Some(ord) = layout.value_layout.var_ords[index] {
                required = required.max(ord + 1);
            }
        }
        Some(required)
    }

    // Ordered index lookups use the same cache without promoting sparse
    // reads into full scan admissions. The caller still resolves visibility
    // and historical versions with its own transaction view.
    pub(super) fn cached_projection_prefix(
        &self,
        plan: &RowDecodePlan,
        outputs: &[usize],
    ) -> Option<usize> {
        let cache = self.buffer_pool.scan_cache.get()?;
        if cache.epoch(&self.file_key).load(Ordering::Acquire) == 0 || self.codec.layouts.is_empty()
        {
            return None;
        }
        self.required_prefix(&plan.columns, outputs)
    }

    // A sparse probe must never turn an ordered batch of heap reads into
    // serial single-page reads from temporary storage. Both the prefetch
    // filter and the consumer must agree on what counts as a resident hit.
    fn resident_projection(&self, page: u64, required: usize) -> Option<Arc<Block>> {
        self.buffer_pool
            .scan_cache
            .get()?
            .lookup(self, page, required)
            .filter(|block| matches!(block.rows, RowBytes::Memory(_)))
    }

    pub(super) fn has_projected_page(&self, page: u64, required: usize) -> bool {
        self.resident_projection(page, required).is_some()
    }

    pub(super) fn visit_projected_page<F>(
        &self,
        rows: &[RowId],
        required: usize,
        plan: &RowDecodePlan,
        mut visit: F,
    ) -> Result<Option<usize>, QueryError>
    where
        F: FnMut(PayloadMvccStoredRow<'_>) -> Result<bool, QueryError>,
    {
        let page = u64::from(rows[0].page_id);
        let Some(block) = self.resident_projection(page, required) else {
            return Ok(None);
        };
        let RowBytes::Memory(bytes) = &block.rows else {
            return Ok(None);
        };
        self.visit_projection_slots(&block, 0, bytes, rows, plan, &mut visit)
            .map(Some)
    }

    /// Sorted bulk lookups can overlap I/O without admitting cold heap pages.
    /// Hint only the requested span of each block, then recheck ownership
    /// before reading. On any miss the ordinary reader resumes at the first
    /// untouched row. In particular a predicate must never run twice.
    pub(super) fn visit_projection_prefix(
        &self,
        rows: &[RowId],
        required: usize,
        plan: &RowDecodePlan,
        mut visit: impl FnMut(PayloadMvccStoredRow<'_>) -> Result<(), QueryError>,
    ) -> Result<usize, QueryError> {
        if rows.len() < 64 || !rows.is_sorted() {
            return Ok(0);
        }
        let Some(cache) = self.buffer_pool.scan_cache.get() else {
            return Ok(0);
        };
        let mut scratch = ProjectionScratch::default();
        let mut start = 0;
        while start < rows.len() {
            crate::engine::cancel::check_cancelled()?;
            let mut ends = [0usize; 32];
            let mut end = start;
            for next in &mut ends {
                if end == rows.len() {
                    break;
                }
                let lo = u64::from(rows[end].page_id);
                let Some(block) = cache.lookup(self, lo, required) else {
                    break;
                };
                let boundary = (lo / PAGES as u64 + 1) * PAGES as u64;
                end += 1;
                while end < rows.len() && u64::from(rows[end].page_id) < boundary {
                    end += 1;
                }
                if let RowBytes::Spilled { data, .. } = &block.rows {
                    let hi = u64::from(rows[end - 1].page_id);
                    let stride = block.positions.len() + usize::from(block.covered_vars > 0);
                    let range =
                        block.page_rows(lo).start * stride..block.page_rows(hi).end * stride;
                    if !data.prefetch(range) && hi == lo {
                        break;
                    }
                }
                *next = end;
            }
            for end in ends {
                if end == 0 {
                    return Ok(start);
                }
                let lo = u64::from(rows[start].page_id);
                let hi = u64::from(rows[end - 1].page_id) + 1;
                let Some(block) = cache.lookup(self, lo, required) else {
                    return Ok(start);
                };
                let Some((first, bytes)) = block.read_rows(lo, hi, &mut scratch) else {
                    return Ok(start);
                };
                self.visit_projection_slots(
                    &block,
                    first,
                    bytes,
                    &rows[start..end],
                    plan,
                    &mut |row| {
                        visit(row)?;
                        Ok(true)
                    },
                )?;
                start = end;
            }
        }
        Ok(start)
    }

    fn visit_projection_slots(
        &self,
        block: &Block,
        first: usize,
        bytes: &[u8],
        rows: &[RowId],
        plan: &RowDecodePlan,
        visit: &mut impl FnMut(PayloadMvccStoredRow<'_>) -> Result<bool, QueryError>,
    ) -> Result<usize, QueryError> {
        let mut body = [0u8; WIDTH + TEXT];
        body[..WIDTH].copy_from_slice(&block.template);
        let stride = block.positions.len() + usize::from(block.covered_vars > 0);
        for (i, &id) in rows.iter().enumerate() {
            let range = block.page_rows(u64::from(id.page_id));
            let row = range.start + id.slot_id as usize;
            if row >= range.end {
                continue;
            }
            let offset = (row - first) * stride;
            block.expand(&bytes[offset..offset + stride], &mut body);
            if !visit(PayloadMvccStoredRow {
                row_id: id,
                header: block.header,
                payload: &body,
                body_offset: 0,
                layout_id: self.codec.active_layout_id,
                has_external: false,
                plan,
                codec: &self.codec,
            })? {
                return Ok(i);
            }
        }
        Ok(rows.len())
    }

    // Only these SQL consumers read a projected value section. Other direct
    // scan callers (index builders, maintenance) still receive full slots.
    pub(super) fn scan_projected_range<F>(
        &self,
        columns: &[usize],
        outputs: &[usize],
        lo: u64,
        hi: u64,
        scratch: &mut DirectScanScratch,
        mut visit: F,
    ) -> Result<(), QueryError>
    where
        F: FnMut(PayloadMvccStoredRow<'_>) -> Result<bool, QueryError>,
    {
        let Some(cache) = self.projection_cache() else {
            return self
                .scan_mvcc_payloads_direct_range_reusing_until(columns, lo, hi, scratch, visit);
        };
        let Some(required) = self.required_prefix(columns, outputs) else {
            return self
                .scan_mvcc_payloads_direct_range_reusing_until(columns, lo, hi, scratch, visit);
        };
        let plan = RowDecodePlan::compile_with_codec(columns, &self.codec);
        let mut page = lo;
        let mut miss = lo;
        while page < hi {
            let next = (page / PAGES as u64 + 1)
                .saturating_mul(PAGES as u64)
                .min(hi);
            if let Some(block) = cache.lookup(self, page, required) {
                if miss < page {
                    let mut stop = false;
                    self.scan_mvcc_payloads_direct_range_reusing_until(
                        columns,
                        miss,
                        page,
                        scratch,
                        |row| {
                            stop = visit(row)?;
                            Ok(stop)
                        },
                    )?;
                    if stop {
                        return Ok(());
                    }
                }
                match block.visit(self, &plan, page, next, &mut scratch.projection, &mut visit)? {
                    Some(true) => return Ok(()),
                    Some(false) => miss = next,
                    None => miss = page,
                }
            }
            page = next;
        }
        if miss < hi {
            self.scan_mvcc_payloads_direct_range_reusing_until(columns, miss, hi, scratch, visit)?;
        }
        Ok(())
    }
}
