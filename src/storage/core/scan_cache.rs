//! Optional, memory-only projections for streaming scans of large heaps.
//! Entries belong to the buffer pool. They contain physical rows, never
//! visibility decisions, predicate results or decoded SQL values.
use super::*;
use crate::engine::executor::mem_budget::ControlledMemoryCharge;

pub(super) const PAGES: usize = 16;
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
    rows: Box<[u8]>,
    charge: ControlledMemoryCharge,
}

fn key(file: &BufferPageFileKey, page: u64) -> Key {
    (file.hash, page / PAGES as u64)
}

impl ScanCache {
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
        if let Some(old) = entries.remove(&k) {
            self.used.fetch_sub(old.charge.bytes(), Ordering::Relaxed);
        }
    }

    pub(super) fn discard(&self, path: &Path) {
        for shard in &self.shards {
            let mut entries = shard.lock();
            self.reset.fetch_add(1, Ordering::Release);
            entries.retain(|_, block| {
                if block.file.path == path {
                    self.used.fetch_sub(block.charge.bytes(), Ordering::Relaxed);
                    false
                } else {
                    true
                }
            });
        }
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
        true
    }

    pub(super) fn reclaim(&self, mut bytes: usize) -> bool {
        if bytes == usize::MAX {
            self.reset.fetch_add(1, Ordering::Release);
        }
        if self.used.load(Ordering::Relaxed) == 0 {
            return false;
        }
        let mut released = false;
        for shard in &self.shards {
            let mut entries = shard.lock();
            while bytes > 0 {
                let Some((_, old)) = entries.pop_first() else {
                    break;
                };
                self.used.fetch_sub(old.charge.bytes(), Ordering::Relaxed);
                bytes = bytes.saturating_sub(old.charge.bytes());
                released = true;
            }
            if bytes == 0 {
                break;
            }
        }
        released
    }

    fn lookup(&self, heap: &HeapFile, page: u64, required: usize) -> Option<Arc<Block>> {
        let file = &heap.file_key;
        let k = key(file, page);
        let entries = self.shard(k).lock();
        let block = entries.get(&k)?;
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
            let Some(block) = Block::encode(heap, pages) else {
                continue;
            };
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
            if let Some(old) = entries.insert(k, Arc::new(block)) {
                self.used.fetch_sub(old.charge.bytes(), Ordering::Relaxed);
            }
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
            rows: rows.into_boxed_slice(),
            charge,
        })
    }

    #[inline]
    fn expand(&self, row: usize, stride: usize, body: &mut [u8; WIDTH + TEXT]) {
        let data = &self.rows[row * stride..(row + 1) * stride];
        for (&pos, &value) in self.positions.iter().zip(data) {
            body[pos as usize] = value;
        }
        if self.covered_vars > 0 {
            let code = data[self.positions.len()];
            body[self.fixed_end..self.fixed_end + TEXT]
                .copy_from_slice(&self.dictionary[code as usize]);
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
        visit: &mut F,
    ) -> Result<bool, QueryError>
    where
        F: FnMut(PayloadMvccStoredRow<'_>) -> Result<bool, QueryError>,
    {
        let mut body = [0u8; WIDTH + TEXT];
        body[..WIDTH].copy_from_slice(&self.template);
        let stride = self.positions.len() + usize::from(self.covered_vars > 0);
        for page_id in lo..hi {
            let rows = self.page_rows(page_id);
            let start = rows.start;
            for row in rows {
                self.expand(row, stride, &mut body);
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
                    return Ok(true);
                }
            }
        }
        Ok(false)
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

    pub(super) fn has_projected_page(&self, page: u64, required: usize) -> bool {
        self.buffer_pool
            .scan_cache
            .get()
            .is_some_and(|cache| cache.lookup(self, page, required).is_some())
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
        let Some(block) = self
            .buffer_pool
            .scan_cache
            .get()
            .and_then(|cache| cache.lookup(self, page, required))
        else {
            return Ok(None);
        };
        let range = block.page_rows(page);
        let mut body = [0u8; WIDTH + TEXT];
        body[..WIDTH].copy_from_slice(&block.template);
        let stride = block.positions.len() + usize::from(block.covered_vars > 0);
        for (i, &id) in rows.iter().enumerate() {
            let row = range.start + id.slot_id as usize;
            if row >= range.end {
                continue;
            }
            block.expand(row, stride, &mut body);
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
                return Ok(Some(i));
            }
        }
        Ok(Some(rows.len()))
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
                if block.visit(self, &plan, page, next, &mut visit)? {
                    return Ok(());
                }
                miss = next;
            }
            page = next;
        }
        if miss < hi {
            self.scan_mvcc_payloads_direct_range_reusing_until(columns, miss, hi, scratch, visit)?;
        }
        Ok(())
    }
}
