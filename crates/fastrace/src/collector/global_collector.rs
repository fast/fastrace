// Copyright 2020 TiKV Project Authors. Licensed under Apache-2.0.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::mpsc;

use asyncband::mpsc::BoundedReceiver;
use fastant::Anchor;
use fastant::Instant;
use parking_lot::Mutex;

use crate::collector::Config;
use crate::collector::EventRecord;
use crate::collector::SpanContext;
use crate::collector::SpanId;
use crate::collector::SpanRecord;
use crate::collector::SpanSet;
use crate::collector::TraceId;
use crate::collector::trace::Batch;
use crate::collector::trace::SHARD_CAPACITY;
use crate::collector::trace::SHARDS;
use crate::collector::trace::Shard;
use crate::local::local_collector::LocalSpansInner;
use crate::local::raw_span::RawKind;
use crate::local::raw_span::RawSpan;
use crate::util::Properties;

static GLOBAL_COLLECTOR: Mutex<Option<GlobalCollector>> = Mutex::new(None);
pub static PIPELINE: OnceLock<Pipeline> = OnceLock::new();

pub enum Signal {
    Wake,
    Flush(mpsc::SyncSender<std::thread::Result<()>>),
}

pub struct Pipeline {
    pub signal: mpsc::SyncSender<Signal>,
    pub shards: [Shard; SHARDS],
    pub limit: AtomicUsize,
}

/// Sets the reporter and its configuration for the current application.
///
/// # Examples
///
/// ```
/// use fastrace::collector::Config;
/// use fastrace::collector::ConsoleReporter;
///
/// fastrace::set_reporter(ConsoleReporter, Config::default());
/// ```
pub fn set_reporter(reporter: impl Reporter, config: Config) {
    #[cfg(feature = "enable")]
    {
        GlobalCollector::start(reporter, config);
    }
}

/// Flushes all pending span records to the reporter immediately.
pub fn flush() {
    #[cfg(all(feature = "enable", target_family = "wasm"))]
    if let Some(collector) = GLOBAL_COLLECTOR.lock().as_mut() {
        let spans = collector.collect();
        collector.reporter.report(spans);
    }
    #[cfg(all(feature = "enable", not(target_family = "wasm")))]
    if let Some(pipeline) = PIPELINE.get() {
        let (done, wait) = mpsc::sync_channel(0);
        pipeline.signal.send(Signal::Flush(done)).unwrap();
        if let Err(panic) = wait.recv().unwrap() {
            std::panic::resume_unwind(panic);
        }
    }
}

/// A trait defining the behavior of a reporter. A reporter is responsible for
/// handling span records, typically by sending them to a remote service for
/// further processing and analysis.
pub trait Reporter: Send + 'static {
    /// Reports a batch of spans to a remote service.
    fn report(&mut self, spans: Vec<SpanRecord>);
}

struct GlobalCollector {
    config: Config,
    reporter: Box<dyn Reporter>,
    receivers: Vec<BoundedReceiver<Batch>>,
    pending: Vec<Batch>,
}

impl GlobalCollector {
    fn start(reporter: impl Reporter, config: Config) {
        let mut global = GLOBAL_COLLECTOR.lock();
        let limit = config.max_entries_per_trace.unwrap_or(usize::MAX);
        if let Some(collector) = global.as_mut() {
            collector.reporter = Box::new(reporter);
            collector.config = config;
            let pipeline = PIPELINE.get().unwrap();
            pipeline.limit.store(limit, Ordering::Relaxed);
            let _ = pipeline.signal.try_send(Signal::Wake);
            return;
        }
        let (signal, notifications) = mpsc::sync_channel(1);
        let mut receivers = Vec::with_capacity(SHARDS);
        let shards = std::array::from_fn(|_| {
            let (sender, receiver) = asyncband::mpsc::bounded(SHARD_CAPACITY);
            receivers.push(receiver);
            Shard {
                sender,
                queued: AtomicUsize::new(0),
            }
        });
        *global = Some(Self {
            config,
            reporter: Box::new(reporter),
            receivers,
            pending: Vec::new(),
        });
        assert!(
            PIPELINE
                .set(Pipeline {
                    signal,
                    shards,
                    limit: AtomicUsize::new(limit),
                })
                .is_ok()
        );

        #[cfg(not(target_family = "wasm"))]
        std::thread::Builder::new()
            .name("fastrace-global-collector".to_string())
            .spawn(move || {
                let mut interval = config.report_interval;
                loop {
                    let signal = notifications.recv_timeout(interval);
                    let result = {
                        let mut global = GLOBAL_COLLECTOR.lock();
                        let collector = global.as_mut().unwrap();
                        let spans = collector.collect();
                        interval = collector.config.report_interval;
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            collector.reporter.report(spans)
                        }))
                    };
                    if let Ok(Signal::Flush(done)) = signal {
                        let _ = done.send(result);
                    }
                }
            })
            .unwrap();
    }

    fn collect(&mut self) -> Vec<SpanRecord> {
        let pipeline = PIPELINE.get().unwrap();
        for (shard, receiver) in pipeline.shards.iter().zip(&mut self.receivers) {
            let before = self.pending.len();
            let available = shard.queued.load(Ordering::Relaxed).min(SHARD_CAPACITY);
            for _ in 0..available {
                let Ok(batch) = receiver.try_recv() else {
                    break;
                };
                self.pending.push(batch);
            }
            let received = self.pending.len() - before;
            if received != 0 {
                shard.queued.fetch_sub(received, Ordering::Relaxed);
            }
        }

        let size = self
            .pending
            .iter()
            .map(|b| b.children.count + usize::from(b.is_root))
            .sum();
        let mut records = Records::new(size);
        let mut late = Vec::new();
        for mut batch in self.pending.drain(..) {
            if !batch.is_root {
                late.push(batch);
                continue;
            }
            let start = records.spans.len();
            for (spans, parent) in batch.children.entries.drain(..) {
                records.append(spans, batch.trace_id, parent);
            }
            records.append(batch.spans, batch.trace_id, batch.parent_id);
            records.mount(start);
        }
        for batch in late {
            let start = records.spans.len();
            records.append(batch.spans, batch.trace_id, batch.parent_id);
            records.mount(start);
        }
        records.mount(0);
        records.spans
    }
}

impl LocalSpansInner {
    pub fn to_span_records(&self, parent: SpanContext) -> Vec<SpanRecord> {
        let mut records = Records::new(self.spans.len());
        records.append_local(
            self.spans.iter().cloned(),
            self.end_time,
            parent.trace_id,
            parent.span_id,
        );
        records.mount(0);
        records.spans
    }
}

#[derive(Default)]
struct Extras {
    properties: Properties,
    events: Vec<EventRecord>,
    links: Vec<SpanContext>,
}

struct Records {
    anchor: Anchor,
    spans: Vec<SpanRecord>,
    extras: HashMap<(TraceId, SpanId), Extras>,
}

impl Records {
    fn new(capacity: usize) -> Self {
        Self {
            anchor: Anchor::new(),
            spans: Vec::with_capacity(capacity),
            extras: HashMap::new(),
        }
    }

    fn append(&mut self, spans: SpanSet, trace_id: TraceId, parent_id: SpanId) {
        match spans {
            SpanSet::Span(span) => self.push(span, trace_id, parent_id),
            SpanSet::LocalSpansInner(local) => {
                self.append_local(local.spans, local.end_time, trace_id, parent_id);
            }
            SpanSet::SharedLocalSpans(local) => match Arc::try_unwrap(local) {
                Ok(local) => self.append_local(local.spans, local.end_time, trace_id, parent_id),
                Err(local) => self.append_local(
                    local.spans.iter().cloned(),
                    local.end_time,
                    trace_id,
                    parent_id,
                ),
            },
        }
    }

    fn append_local(
        &mut self,
        spans: impl IntoIterator<Item = RawSpan>,
        end_time: Instant,
        trace_id: TraceId,
        parent_id: SpanId,
    ) {
        for mut span in spans {
            let parent = span.parent_id.unwrap_or(parent_id);
            if span.end_instant == Instant::ZERO {
                span.end_instant = end_time;
            }
            self.push(span, trace_id, parent);
        }
    }

    fn push(&mut self, span: RawSpan, trace_id: TraceId, parent_id: SpanId) {
        match span.raw_kind {
            RawKind::Span | RawKind::Parent => {
                let begin_time_unix_ns = span.begin_instant.as_unix_nanos(&self.anchor);
                let end_time_unix_ns = span.end_instant.as_unix_nanos(&self.anchor);
                self.spans.push(SpanRecord {
                    trace_id,
                    span_id: span.id,
                    parent_id,
                    begin_time_unix_ns,
                    duration_ns: end_time_unix_ns.saturating_sub(begin_time_unix_ns),
                    name: span.name,
                    properties: span.properties,
                    events: Vec::new(),
                    links: span.links,
                });
            }
            RawKind::Event => {
                self.extras
                    .entry((trace_id, parent_id))
                    .or_default()
                    .events
                    .push(EventRecord {
                        name: span.name,
                        timestamp_unix_ns: span.begin_instant.as_unix_nanos(&self.anchor),
                        properties: span.properties,
                    });
            }
            RawKind::Properties => {
                merge(
                    &mut self
                        .extras
                        .entry((trace_id, parent_id))
                        .or_default()
                        .properties,
                    span.properties,
                );
            }
            RawKind::Link => {
                merge(
                    &mut self.extras.entry((trace_id, parent_id)).or_default().links,
                    span.links,
                );
            }
        }
    }

    fn mount(&mut self, start: usize) {
        for record in &mut self.spans[start..] {
            if self.extras.is_empty() {
                break;
            }
            if let Some(extra) = self.extras.remove(&(record.trace_id, record.span_id)) {
                merge(&mut record.events, extra.events);
                merge(&mut record.properties, extra.properties);
                merge(&mut record.links, extra.links);
            }
        }
    }
}

fn merge<T>(target: &mut Vec<T>, items: Vec<T>) {
    if target.is_empty() {
        *target = items;
    } else {
        target.extend(items);
    }
}
