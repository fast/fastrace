use std::cell::Cell;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use asyncband::mpsc::BoundedSender;
use parking_lot::Mutex;

use crate::collector::DEFAULT_CAPACITY;
use crate::collector::SpanId;
use crate::collector::SpanSet;
use crate::collector::TraceId;
use crate::collector::global_collector::PIPELINE;
use crate::collector::global_collector::Signal;
use crate::local::local_collector::LocalSpansInner;
use crate::local::raw_span::RawSpan;

pub const SHARDS: usize = 8;
pub const SHARD_CAPACITY: usize = DEFAULT_CAPACITY / SHARDS;
const ROOT_RESERVE: usize = 3;
const BLOCK_SIZE: usize = 16;

thread_local! {
    static LAST_BATCH_SIZE: Cell<usize> = const { Cell::new(0) };
}

#[repr(align(64))]
pub struct Shard {
    pub sender: BoundedSender<Batch>,
    pub queued_blocks: AtomicUsize,
}

impl Shard {
    fn reserve(&self, blocks: usize) -> Option<(&Self, usize)> {
        let mut used = self.queued_blocks.load(Ordering::Relaxed);
        while used + blocks <= SHARD_CAPACITY {
            match self.queued_blocks.compare_exchange_weak(
                used,
                used + blocks,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some((self, used)),
                Err(current) => used = current,
            }
        }
        None
    }

    #[inline]
    fn send(&self, batch: Batch) -> bool {
        let blocks = batch.blocks();
        let slot = self.reserve(blocks).or_else(|| {
            PIPELINE
                .get()?
                .shards
                .iter()
                .find_map(|shard| shard.reserve(blocks))
        });
        let Some((shard, used)) = slot else {
            return false;
        };
        if shard.sender.try_send(batch).is_err() {
            shard.queued_blocks.fetch_sub(blocks, Ordering::Relaxed);
            return false;
        }
        const WAKE: usize = SHARD_CAPACITY / 2;
        if used < WAKE && used + blocks >= WAKE {
            let _ = PIPELINE.get().unwrap().signal.try_send(Signal::Wake);
        }
        true
    }
}

pub struct Batch {
    pub trace_id: TraceId,
    pub parent_id: SpanId,
    pub is_root: bool,
    pub spans: SpanSet,
    pub children: Vec<(SpanSet, SpanId)>,
    pub count: usize,
}

impl Batch {
    pub fn blocks(&self) -> usize {
        self.count.div_ceil(BLOCK_SIZE)
    }
}

impl SpanSet {
    fn take(self, available: usize) -> Option<(Self, usize)> {
        let n = match &self {
            SpanSet::Span(_) => 1,
            SpanSet::LocalSpansInner(local) => local.spans.len(),
            SpanSet::SharedLocalSpans(local) => local.spans.len(),
        }
        .min(available);
        if n == 0 {
            return None;
        }
        let spans = match self {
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
        };
        Some((spans, n))
    }
}

pub enum Charge {
    Child,
    Reserved,
    RootItem,
}

pub struct Trace {
    trace_id: TraceId,
    shard: &'static Shard,
    state: AssertUnwindSafe<Mutex<State>>,
}

enum State {
    Open {
        children: Vec<(SpanSet, SpanId)>,
        remaining: usize,
    },
    Canceled,
    Finished(usize),
}

impl State {
    fn claim(&mut self, n: usize) -> usize {
        let (remaining, reserve) = match self {
            State::Open { remaining, .. } => (remaining, ROOT_RESERVE),
            State::Finished(remaining) => (remaining, 0),
            State::Canceled => return 0,
        };
        let granted = n.min(remaining.saturating_sub(reserve));
        *remaining -= granted;
        granted
    }
}

impl Trace {
    pub fn start(trace_id: TraceId, id: SpanId) -> Option<Arc<Self>> {
        let pipeline = PIPELINE.get()?;
        let start = ((id.0 >> 32) ^ (id.0 >> 6)) as usize % SHARDS;
        for offset in 0..SHARDS {
            let shard = &pipeline.shards[(start + offset) % SHARDS];
            if shard.queued_blocks.load(Ordering::Relaxed) < SHARD_CAPACITY {
                return Some(Arc::new(Self {
                    trace_id,
                    shard,
                    state: AssertUnwindSafe(Mutex::new(State::Open {
                        children: Vec::new(),
                        remaining: DEFAULT_CAPACITY - 1,
                    })),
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
        if state.claim(1) == 0 {
            return false;
        }
        reserved.store(true, Ordering::Relaxed);
        true
    }

    pub fn reserve_local(&self, n: usize) -> usize {
        self.state.lock().claim(n)
    }

    pub fn cancel(&self) {
        let old = std::mem::replace(&mut *self.state.lock(), State::Canceled);
        drop(old);
    }

    pub fn finish(&self, parent_id: SpanId, span: RawSpan) {
        let mut state = self.state.lock();
        let State::Open {
            children,
            remaining,
        } = std::mem::replace(&mut *state, State::Canceled)
        else {
            return;
        };
        const MAX_PREALLOC: usize = 8;
        let size = children.len().min(MAX_PREALLOC);
        let _ = LAST_BATCH_SIZE.try_with(|last| last.set(size));
        if self.shard.send(Batch {
            trace_id: self.trace_id,
            parent_id,
            is_root: true,
            spans: SpanSet::Span(span),
            children,
            count: DEFAULT_CAPACITY - remaining,
        }) {
            *state = State::Finished(remaining);
        }
    }

    #[inline]
    pub fn push(&self, parent_id: SpanId, span: RawSpan, charge: Charge) {
        let mut state = self.state.lock();
        match &mut *state {
            State::Open {
                children,
                remaining,
            } => {
                match charge {
                    Charge::Reserved => {}
                    Charge::Child if *remaining > ROOT_RESERVE => *remaining -= 1,
                    Charge::RootItem if *remaining > 0 => *remaining -= 1,
                    _ => return,
                }
                if children.capacity() == 0 {
                    let size = LAST_BATCH_SIZE.try_with(Cell::take).unwrap_or_default();
                    children.reserve_exact(size.max(1));
                }
                children.push((SpanSet::Span(span), parent_id));
            }
            State::Finished(remaining) => {
                let reserved = usize::from(matches!(charge, Charge::Reserved));
                self.late(parent_id, SpanSet::Span(span), remaining, reserved);
            }
            State::Canceled => {}
        }
    }

    pub fn submit(&self, parent_id: SpanId, spans: SpanSet, reserved: usize) {
        let mut state = self.state.lock();
        match &mut *state {
            State::Open {
                children,
                remaining,
            } => {
                if let Some((spans, count)) =
                    spans.take(remaining.saturating_sub(ROOT_RESERVE) + reserved)
                {
                    *remaining -= count - reserved;
                    children.push((spans, parent_id));
                }
            }
            State::Finished(remaining) => self.late(parent_id, spans, remaining, reserved),
            State::Canceled => {}
        }
    }

    #[cold]
    fn late(&self, parent_id: SpanId, spans: SpanSet, remaining: &mut usize, reserved: usize) {
        let Some((spans, count)) = spans.take(*remaining + reserved) else {
            return;
        };
        if self.shard.send(Batch {
            trace_id: self.trace_id,
            parent_id,
            is_root: false,
            spans,
            children: Vec::new(),
            count,
        }) {
            *remaining -= count - reserved;
        }
    }
}
