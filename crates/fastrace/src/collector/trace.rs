use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use asyncband::mpsc::BoundedSender;
use asyncband::mpsc::Permit;
use parking_lot::Mutex;

use crate::collector::SpanId;
use crate::collector::SpanSet;
use crate::collector::TraceId;
use crate::collector::global_collector::PIPELINE;
use crate::collector::global_collector::Signal;
use crate::local::local_collector::LocalSpansInner;
use crate::local::raw_span::RawSpan;

pub const SHARDS: usize = 8;
pub const CAPACITY: usize = 10240 / SHARDS;
const MAX_EXTRA: usize = 131072;
const MAX_BUFFERS: usize = 32768;
static BUFFERS: AtomicUsize = AtomicUsize::new(0);
static EXTRA_CHILDREN: AtomicUsize = AtomicUsize::new(0);
const INCLUDED: usize = 8;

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
        if pending == CAPACITY / 2 {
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

    fn excess(n: usize) -> usize {
        n.saturating_sub(INCLUDED).next_multiple_of(INCLUDED)
    }

    #[inline]
    fn charge(&mut self, n: usize) -> usize {
        let before = self.count;
        let next = before + n;
        self.count = if next > before.next_multiple_of(INCLUDED) {
            self.reserve(next)
        } else {
            next
        };
        self.count - before
    }

    fn reserve(&self, next: usize) -> usize {
        if self.count == 0 && BUFFERS.fetch_add(1, Ordering::Relaxed) >= MAX_BUFFERS {
            BUFFERS.fetch_sub(1, Ordering::Relaxed);
            return 0;
        }
        let reserved = Self::excess(self.count);
        let additional = Self::excess(next) - reserved;
        if additional == 0 {
            return next;
        }
        let used = EXTRA_CHILDREN
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                (used < MAX_EXTRA).then_some((used + additional).min(MAX_EXTRA))
            })
            .unwrap_or(MAX_EXTRA);
        next.min(INCLUDED + reserved + (MAX_EXTRA - used))
    }

    fn take(&mut self, spans: SpanSet, limit: usize) -> Option<SpanSet> {
        let n = match &spans {
            SpanSet::Span(_) => 1,
            SpanSet::LocalSpansInner(local) => local.spans.len(),
            SpanSet::SharedLocalSpans(local) => local.spans.len(),
        };
        let n = self.charge(n.min(limit - self.count));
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
        if self.count > 0 {
            BUFFERS.fetch_sub(1, Ordering::Relaxed);
        }
        if self.count > INCLUDED {
            EXTRA_CHILDREN.fetch_sub(Self::excess(self.count), Ordering::Relaxed);
        }
    }
}

pub struct Trace {
    pub collect_id: usize,
    trace_id: TraceId,
    shard: &'static Shard,
    limit: usize,
    state: Mutex<State>,
}

enum State {
    Open(Children),
    Canceled,
    Finished(usize),
}

impl Trace {
    pub fn start(trace_id: TraceId, id: SpanId) -> Option<Arc<Self>> {
        let pipeline = PIPELINE.get()?;
        let limit = pipeline.limit.load(Ordering::Relaxed).checked_sub(1)?;
        let start = ((id.0 >> 32) ^ (id.0 >> 6)) as usize % SHARDS;
        for offset in 0..SHARDS {
            let shard = &pipeline.shards[(start + offset) % SHARDS];
            if shard.queued.load(Ordering::Relaxed) < CAPACITY {
                return Some(Arc::new(Self {
                    trace_id,
                    collect_id: id.0 as usize,
                    shard,
                    limit,
                    state: Mutex::new(State::Open(Children::new())),
                }));
            }
        }
        None
    }

    pub fn cancel(&self) {
        let old = std::mem::replace(&mut *self.state.lock(), State::Canceled);
        drop(old);
    }

    pub fn finish(&self, parent_id: SpanId, span: RawSpan) {
        let mut state = self.state.lock();
        if let State::Open(children) = &mut *state {
            let children = std::mem::replace(children, Children::new());
            *state = State::Finished(self.limit - children.count);
            let _ = LAST_BATCH_SIZE.try_with(|last| last.set(children.entries.len().min(INCLUDED)));
            let Some((shard, slot)) = self.shard.reserve() else {
                return;
            };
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
    pub fn push(&self, parent_id: SpanId, span: RawSpan) {
        let mut state = self.state.lock();
        match &mut *state {
            State::Open(children) => {
                if children.count < self.limit && children.charge(1) != 0 {
                    if children.entries.capacity() == 0 {
                        let size = LAST_BATCH_SIZE.try_with(Cell::get).unwrap_or_default();
                        children.entries.reserve(size.min(self.limit));
                    }
                    children.entries.push((SpanSet::Span(span), parent_id));
                }
            }
            State::Finished(remaining) => self.late(parent_id, SpanSet::Span(span), remaining),
            State::Canceled => {}
        }
    }

    pub fn submit(&self, parent_id: SpanId, spans: SpanSet) {
        let mut state = self.state.lock();
        match &mut *state {
            State::Open(children) => {
                if let Some(spans) = children.take(spans, self.limit) {
                    children.entries.push((spans, parent_id));
                }
            }
            State::Finished(remaining) => self.late(parent_id, spans, remaining),
            State::Canceled => {}
        }
    }

    fn late(&self, parent_id: SpanId, spans: SpanSet, remaining: &mut usize) {
        if *remaining == 0 {
            return;
        }
        let Some((shard, slot)) = self.shard.reserve() else {
            return;
        };
        let mut children = Children::new();
        if let Some(spans) = children.take(spans, *remaining) {
            *remaining -= children.count;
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
