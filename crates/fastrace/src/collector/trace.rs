use std::cell::Cell;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use asyncband::mpsc::BoundedSender;
use asyncband::mpsc::Permit;
use parking_lot::Mutex;

use crate::collector::DEFAULT_CAPACITY;
use crate::collector::SpanId;
use crate::collector::SpanSet;
use crate::collector::TraceId;
use crate::collector::global_collector::PIPELINE;
use crate::collector::global_collector::Signal;
use crate::local::local_collector::LocalSpansInner;
use crate::local::raw_span::RawKind;
use crate::local::raw_span::RawSpan;

pub const SHARDS: usize = 8;
pub const SHARD_CAPACITY: usize = DEFAULT_CAPACITY / SHARDS;
const BLOCK_SIZE: usize = 16;
static AVAILABLE_BLOCKS: AtomicUsize = AtomicUsize::new(DEFAULT_CAPACITY);

thread_local! {
    static LAST_BATCH_SIZE: Cell<usize> = const { Cell::new(0) };
}

#[repr(align(64))]
pub struct Shard {
    pub sender: BoundedSender<Batch>,
    pub queued: AtomicUsize,
}

type Slot = Permit<'static, Batch>;

impl Shard {
    fn reserve(&'static self) -> Option<(&'static Shard, Slot)> {
        if let Ok(slot) = self.sender.try_reserve() {
            return Some((self, slot));
        }
        for shard in &PIPELINE.get()?.shards {
            if let Ok(slot) = shard.sender.try_reserve() {
                return Some((shard, slot));
            }
        }
        None
    }

    fn send(&self, slot: Slot, batch: Batch) {
        let pending = self.queued.fetch_add(1, Ordering::Relaxed);
        if slot.send(batch).is_err() {
            self.queued.fetch_sub(1, Ordering::Relaxed);
            return;
        }
        if pending == SHARD_CAPACITY / 2 {
            let _ = PIPELINE.get().unwrap().signal.try_send(Signal::Wake);
        }
    }
}

pub struct Batch {
    pub trace_id: TraceId,
    pub parent_id: SpanId,
    pub is_root: bool,
    pub spans: SpanSet,
    pub children: Children,
}

pub struct Children {
    pub entries: Vec<(SpanSet, SpanId)>,
    pub count: usize,
}

impl Children {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
            count: 0,
        }
    }

    fn shared_blocks(count: usize) -> usize {
        count.saturating_sub(1) / BLOCK_SIZE
    }

    #[inline]
    fn charge(&mut self, n: usize) -> usize {
        let before = self.count;
        let next = before + n;
        self.count = if next <= before.next_multiple_of(BLOCK_SIZE).max(BLOCK_SIZE) {
            next
        } else {
            self.grow(next)
        };
        self.count - before
    }

    fn grow(&self, next: usize) -> usize {
        const RESERVE: usize = DEFAULT_CAPACITY / BLOCK_SIZE;
        let held = Self::shared_blocks(self.count);
        let wanted = Self::shared_blocks(next) - held;
        let mut free = AVAILABLE_BLOCKS.load(Ordering::Relaxed);
        loop {
            let available = free
                .saturating_sub(RESERVE)
                .max(usize::from(held == 0 && free != 0));
            let grant = available.min(wanted);
            if grant == 0 {
                return (held + 1) * BLOCK_SIZE;
            }
            match AVAILABLE_BLOCKS.compare_exchange_weak(
                free,
                free - grant,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return next.min((held + grant + 1) * BLOCK_SIZE),
                Err(current) => free = current,
            }
        }
    }

    #[cold]
    fn replace_leaf(&mut self, next: &mut usize, item: RawSpan, root: SpanId) {
        if *next == 0 {
            for i in 0..self.entries.len() {
                if !matches!(&self.entries[i].0, SpanSet::Span(s) if s.raw_kind == RawKind::Span) {
                    self.entries.swap(*next, i);
                    *next += 1;
                }
            }
        }
        if let Some(entry) = self.entries.get_mut(*next)
            && matches!(&entry.0, SpanSet::Span(s) if s.raw_kind == RawKind::Span)
        {
            *entry = (SpanSet::Span(item), root);
            *next += 1;
        }
    }

    fn take(&mut self, spans: SpanSet, limit: usize, reserved: usize) -> Option<SpanSet> {
        let n = match &spans {
            SpanSet::Span(_) => 1,
            SpanSet::LocalSpansInner(local) => local.spans.len(),
            SpanSet::SharedLocalSpans(local) => local.spans.len(),
        };
        let n = reserved + self.charge((n - reserved).min(limit - self.count));
        if n == 0 {
            return None;
        }
        Some(match spans {
            SpanSet::LocalSpansInner(mut local) if local.spans.len() > n => {
                local.spans.truncate(n);
                local.spans.shrink_to_fit();
                SpanSet::LocalSpansInner(local)
            }
            SpanSet::SharedLocalSpans(local) if local.spans.len() > n => {
                SpanSet::LocalSpansInner(LocalSpansInner {
                    spans: local.spans[..n].to_vec(),
                    end_time: local.end_time,
                })
            }
            spans => spans,
        })
    }
}

impl Drop for Children {
    fn drop(&mut self) {
        let blocks = Self::shared_blocks(self.count);
        if blocks > 0 {
            AVAILABLE_BLOCKS.fetch_add(blocks, Ordering::Relaxed);
        }
    }
}

pub struct Trace {
    trace_id: TraceId,
    shard: &'static Shard,
    limit: usize,
    state: AssertUnwindSafe<Mutex<State>>,
}

enum State {
    Open(Children, usize),
    Canceled,
    Finished(usize),
}

impl State {
    fn claim(&mut self, n: usize, limit: usize) -> usize {
        match self {
            State::Open(children, _) => children.charge(n.min(limit - children.count)),
            State::Finished(remaining) => {
                let granted = n.min(*remaining);
                *remaining -= granted;
                granted
            }
            State::Canceled => 0,
        }
    }
}

impl Trace {
    pub fn start(trace_id: TraceId, id: SpanId) -> Option<Arc<Self>> {
        let pipeline = PIPELINE.get()?;
        let limit = pipeline.limit.load(Ordering::Relaxed).checked_sub(1)?;
        let start = ((id.0 >> 32) ^ (id.0 >> 6)) as usize % SHARDS;
        for offset in 0..SHARDS {
            let shard = &pipeline.shards[(start + offset) % SHARDS];
            if shard.queued.load(Ordering::Relaxed) < SHARD_CAPACITY {
                return Some(Arc::new(Self {
                    trace_id,
                    shard,
                    limit,
                    state: AssertUnwindSafe(Mutex::new(State::Open(Children::new(), 0))),
                }));
            }
        }
        None
    }

    pub fn reserve_parent(&self, reserved: &AtomicBool) -> bool {
        let mut state = self.state.lock();
        if reserved.load(Ordering::Relaxed) {
            return true;
        }
        if state.claim(1, self.limit) == 0 {
            return false;
        }
        reserved.store(true, Ordering::Relaxed);
        true
    }

    pub fn reserve_local(&self, n: usize) -> usize {
        self.state.lock().claim(n, self.limit)
    }

    pub fn cancel(&self) {
        let old = std::mem::replace(&mut *self.state.lock(), State::Canceled);
        drop(old);
    }

    pub fn finish(&self, parent_id: SpanId, span: RawSpan) {
        let mut state = self.state.lock();
        if let State::Open(children, _) = &mut *state {
            let children = std::mem::replace(children, Children::new());

            const MAX_PREALLOC: usize = 8;
            let size = children.entries.len().min(MAX_PREALLOC);
            let _ = LAST_BATCH_SIZE.try_with(|last| last.set(size));
            let Some((shard, slot)) = self.shard.reserve() else {
                *state = State::Canceled;
                return;
            };
            *state = State::Finished(self.limit - children.count);
            shard.send(
                slot,
                Batch {
                    trace_id: self.trace_id,
                    parent_id,
                    is_root: true,
                    spans: SpanSet::Span(span),
                    children,
                },
            );
        }
    }

    #[inline]
    pub fn push(&self, parent_id: SpanId, span: RawSpan, root_item: bool) {
        let mut state = self.state.lock();
        match &mut *state {
            State::Open(children, next_leaf) => {
                if span.raw_kind != RawKind::Parent {
                    if children.count >= self.limit || children.charge(1) == 0 {
                        if root_item {
                            children.replace_leaf(next_leaf, span, parent_id);
                        }
                        return;
                    }
                    *next_leaf = 0;
                }
                if children.entries.capacity() == 0 {
                    let size = LAST_BATCH_SIZE.try_with(Cell::take).unwrap_or_default();
                    children.entries.reserve_exact(size.clamp(1, self.limit));
                }
                children.entries.push((SpanSet::Span(span), parent_id));
            }
            State::Finished(remaining) => {
                let reserved = usize::from(span.raw_kind == RawKind::Parent);
                self.late(parent_id, SpanSet::Span(span), remaining, reserved);
            }
            State::Canceled => {}
        }
    }

    pub fn submit(&self, parent_id: SpanId, spans: SpanSet, reserved: usize) {
        let mut state = self.state.lock();
        match &mut *state {
            State::Open(children, next_leaf) => {
                if let Some(spans) = children.take(spans, self.limit, reserved) {
                    *next_leaf = 0;
                    children.entries.push((spans, parent_id));
                }
            }
            State::Finished(remaining) => self.late(parent_id, spans, remaining, reserved),
            State::Canceled => {}
        }
    }

    #[cold]
    fn late(&self, parent_id: SpanId, spans: SpanSet, remaining: &mut usize, reserved: usize) {
        if *remaining == 0 && reserved == 0 {
            return;
        }
        let Some((shard, slot)) = self.shard.reserve() else {
            return;
        };
        let mut children = Children::new();
        if let Some(spans) = children.take(spans, *remaining + reserved, 0) {
            *remaining -= children.count.saturating_sub(reserved);
            shard.send(
                slot,
                Batch {
                    trace_id: self.trace_id,
                    parent_id,
                    is_root: false,
                    spans,
                    children,
                },
            );
        }
    }
}
