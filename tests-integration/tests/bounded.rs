use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use fastrace::Event;
use fastrace::Span;
use fastrace::collector::Config;
use fastrace::collector::Reporter;
use fastrace::collector::SpanContext;
use fastrace::collector::SpanRecord;
use fastrace::collector::TestReporter;
use fastrace::future::FutureExt;
use fastrace::local::LocalCollector;
use fastrace::local::LocalSpan;
use fastrace::local::LocalSpans;
use serial_test::serial;

const TRACE_CAPACITY: usize = 10_240;
const ROOT_RESERVE: usize = 3;

fn root_with_room(remaining: usize) -> Span {
    let root = Span::root("root", SpanContext::random());
    let link = SpanContext::random();
    for _ in 0..TRACE_CAPACITY - 1 - remaining {
        root.add_link(link);
    }
    root
}

#[test]
#[serial]
fn cross_thread_completion_and_cancel() {
    let (reporter, spans) = TestReporter::new();
    fastrace::set_reporter(reporter, Config::default());
    let root = Span::root("root", SpanContext::random());
    let late = Span::enter_with_parent("late", &root);
    let canceled = Span::root("cancel", SpanContext::random());
    let pending = Span::enter_with_parent("pending", &canceled);
    let pair = thread::spawn(move || {
        drop(Span::enter_with_parent("child", &root));
        drop(Span::enter_with_parent("discard", &canceled));
        fastrace::flush();
        canceled.cancel();
        canceled.cancel();
        (root, canceled)
    })
    .join()
    .unwrap();
    thread::spawn(move || drop(pair)).join().unwrap();
    fastrace::flush();
    let mut names: Vec<_> = spans.lock().drain(..).map(|s| s.name).collect();
    names.sort();
    assert_eq!(names, ["child", "root"]);
    drop(pending);
    drop(late);
    fastrace::flush();
    let spans = spans.lock();
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].name, "late");
}

#[test]
#[serial]
#[allow(deprecated)]
fn legacy_limit_remains_a_noop() {
    let (reporter, spans) = TestReporter::new();
    fastrace::set_reporter(reporter, Config::default().max_spans_per_trace(Some(0)));
    drop(Span::root("root", SpanContext::random()));
    fastrace::flush();
    assert_eq!(spans.lock().len(), 1);
}

#[test]
#[serial]
fn trace_limit_includes_root_events_and_local_batches() {
    let (reporter, spans) = TestReporter::new();
    fastrace::set_reporter(reporter, Config::default());
    let root = Span::root("root", SpanContext::random());
    root.add_event(Event::new("event"));
    let late = Span::enter_with_parent("late", &root);
    {
        let _g = root.set_local_parent();
        for _ in 0..TRACE_CAPACITY {
            drop(LocalSpan::enter_with_local_parent("local"));
        }
    }
    for _ in 0..100 {
        drop(Span::enter_with_parent("excess", &root));
    }
    fastrace::flush();
    assert!(spans.lock().is_empty());
    drop(root);
    drop(late);
    fastrace::flush();
    let spans = spans.lock();
    assert_eq!(spans.len(), TRACE_CAPACITY - ROOT_RESERVE);
    assert_eq!(
        spans.iter().filter(|s| s.name == "local").count(),
        TRACE_CAPACITY - ROOT_RESERVE - 2
    );
    assert!(spans.iter().any(|s| s.name == "late"));
    let r = spans.iter().find(|s| s.name == "root").unwrap();
    assert_eq!(r.events.len(), 1);
    assert_eq!(r.events[0].name, "event");
}

#[test]
#[serial]
fn shared_local_batch_respects_each_roots_limit() {
    let (reporter, spans) = TestReporter::new();
    fastrace::set_reporter(reporter, Config::default());
    let local = local_batch(8);
    for remaining in [0, ROOT_RESERVE, ROOT_RESERVE + 3, TRACE_CAPACITY - 1] {
        let root = root_with_room(remaining);
        root.push_child_spans(local.clone());
        drop(root);
        fastrace::flush();
        let mut records = spans.lock();
        assert_eq!(
            records.len(),
            1 + remaining.saturating_sub(ROOT_RESERVE).min(8)
        );
        let root = records.iter().find(|s| s.name == "root").unwrap();
        assert_eq!(root.links.len(), TRACE_CAPACITY - 1 - remaining);
        records.clear();
    }
}

#[test]
#[serial]
fn open_roots_do_not_reserve_queue_capacity() {
    let (reporter, spans) = TestReporter::new();
    fastrace::set_reporter(reporter, Config::default());
    let mut open = Vec::new();
    for _ in 0..40_000 {
        let root = Span::root("open", SpanContext::random());
        drop(Span::enter_with_parent("handshake", &root));
        open.push(root);
    }
    let short = Span::root("short", SpanContext::random());
    short.add_event(Event::new("event"));
    drop(Span::enter_with_parent("child", &short));
    drop(short);
    fastrace::flush();
    for root in open {
        root.cancel();
    }
    fastrace::flush();
    let spans = spans.lock();
    assert_eq!(spans.len(), 2);
    let short = spans.iter().find(|s| s.name == "short").unwrap();
    assert_eq!(short.events[0].name, "event");
    assert!(
        spans
            .iter()
            .any(|s| s.name == "child" && s.parent_id == short.span_id)
    );
}

struct Gate {
    batches: mpsc::Sender<Vec<SpanRecord>>,
    release: mpsc::Receiver<()>,
}

impl Reporter for Gate {
    fn report(&mut self, spans: Vec<SpanRecord>) {
        if spans.is_empty() {
            return;
        }
        let blocked = spans[0].name == "gate";
        self.batches.send(spans).unwrap();
        if blocked {
            self.release.recv_timeout(Duration::from_secs(15)).unwrap();
        }
    }
}

fn gated_reporter() -> (mpsc::Receiver<Vec<SpanRecord>>, mpsc::Sender<()>) {
    let (batches, received) = mpsc::channel();
    let (resume, release) = mpsc::channel();
    fastrace::set_reporter(
        Gate { batches, release },
        Config::default().report_interval(Duration::from_secs(60)),
    );
    fastrace::flush();
    (received, resume)
}

#[test]
#[serial]
fn full_queues_discard_batches_without_replay() {
    let (received, resume) = gated_reporter();
    drop(Span::root("gate", SpanContext::random()));
    let flush = thread::spawn(fastrace::flush);
    received.recv_timeout(Duration::from_secs(15)).unwrap();
    let root = Span::root("admitted", SpanContext::random());
    drop(Span::enter_with_parent("buffered", &root));
    let late = Span::enter_with_parent("late", &root);
    for _ in 0..20_000 {
        drop(Span::root("burst", SpanContext::random()));
    }
    thread::spawn(move || drop(root)).join().unwrap();
    let context = SpanContext::random();
    let rejected = Span::root("rejected", context);
    let propagated = SpanContext::from_span(&rejected).unwrap();
    assert_eq!(context.trace_id, propagated.trace_id);
    assert_eq!(context.sampled, propagated.sampled);
    resume.send(()).unwrap();
    flush.join().unwrap();
    fastrace::flush();
    let burst: Vec<_> = received.try_iter().flatten().collect();
    assert_eq!(burst.len(), TRACE_CAPACITY);
    assert!(burst.iter().all(|s| s.name == "burst"));
    check_unrecorded_context(rejected);
    drop(late);
    drop(Span::root("recovered", SpanContext::random()));
    fastrace::flush();
    let names: Vec<_> = received.try_iter().flatten().map(|s| s.name).collect();
    assert_eq!(names, ["recovered"]);
}

#[test]
#[serial]
fn owned_items_follow_their_parent_across_threads() {
    let (reporter, spans) = TestReporter::new();
    fastrace::set_reporter(
        reporter,
        Config::default().report_interval(Duration::from_secs(60)),
    );
    fastrace::flush();
    let link = SpanContext::random();
    let root = Span::root("root", SpanContext::random());
    let child = Span::enter_with_parent(String::from("child"), &root)
        .with_property(|| ("first", String::from("one")));
    let late = Span::enter_with_parent(String::from("late"), &root);
    let root_id = SpanContext::from_span(&root).unwrap().span_id;
    let finish = |span: Span| {
        thread::spawn(move || {
            span.add_property(|| ("second", String::from("two")));
            span.add_link(link);
            span.add_event(
                Event::new(String::from("done")).with_property(|| ("rows", String::from("42"))),
            );
            let _guard = span.set_local_parent();
            let _local = LocalSpan::enter_with_local_parent(String::from("nested"))
                .with_property(|| ("local", String::from("value")));
        })
        .join()
        .unwrap();
    };
    finish(child);
    drop(root);
    fastrace::flush();
    finish(late);
    fastrace::flush();
    let spans = spans.lock();
    assert_eq!(spans.len(), 5);
    for name in ["child", "late"] {
        let child = spans.iter().find(|s| s.name == name).unwrap();
        assert_eq!(child.parent_id, root_id);
        assert_eq!(child.links, [link]);
        if name == "child" {
            assert_eq!(child.properties[0], ("first".into(), "one".into()));
        }
        assert_eq!(
            child.properties.last().unwrap(),
            &("second".into(), "two".into())
        );
        assert_eq!(child.events.len(), 1);
        assert_eq!(child.events[0].name, "done");
        assert_eq!(child.events[0].properties, [("rows".into(), "42".into())]);
        let nested = spans.iter().find(|s| s.parent_id == child.span_id).unwrap();
        assert_eq!(nested.name, "nested");
        assert_eq!(nested.properties, [("local".into(), "value".into())]);
    }
}

#[test]
#[serial]
fn shared_local_items_survive_reuse() {
    let (reporter, spans) = TestReporter::new();
    fastrace::set_reporter(
        reporter,
        Config::default().report_interval(Duration::from_secs(60)),
    );
    fastrace::flush();
    let collector = LocalCollector::start();
    let link = SpanContext::random();
    {
        let _local = LocalSpan::enter_with_local_parent(String::from("local"))
            .with_property(|| ("name", String::from("value")));
        LocalSpan::add_event(Event::new(String::from("first")));
        LocalSpan::add_link(link);
        LocalSpan::add_event(Event::new(String::from("second")));
    }
    let local = collector.collect();
    let context = SpanContext::random();
    let parents = [local.clone(), local].map(|batch| {
        let root = Span::root("root", context);
        root.push_child_spans(batch);
        SpanContext::from_span(&root).unwrap().span_id
    });
    fastrace::flush();
    let spans = spans.lock();
    assert_eq!(spans.len(), 4);
    for parent in parents {
        let child = spans.iter().find(|s| s.parent_id == parent).unwrap();
        assert_eq!(child.name, "local");
        assert_eq!(child.properties, [("name".into(), "value".into())]);
        assert_eq!(child.links, [link]);
        assert_eq!(child.events.len(), 2);
        assert_eq!(child.events[0].name, "first");
        assert_eq!(child.events[1].name, "second");
    }
}

#[test]
#[serial]
fn late_shared_local_items_stay_with_each_parent() {
    let (reporter, spans) = TestReporter::new();
    fastrace::set_reporter(
        reporter,
        Config::default().report_interval(Duration::from_secs(60)),
    );
    fastrace::flush();
    let collector = LocalCollector::start();
    let link = SpanContext::random();
    {
        let _local = LocalSpan::enter_with_local_parent("local");
        LocalSpan::add_property(|| ("key", "value"));
        LocalSpan::add_event(Event::new("done"));
        LocalSpan::add_link(link);
    }
    let local = collector.collect();
    let context = SpanContext::random();
    for late in [[false, true], [true, true]] {
        let parents = late.map(|late| {
            let root = Span::root("root", context);
            let parent = Span::enter_with_parent("parent", &root);
            if late {
                drop(root);
            }
            parent.push_child_spans(local.clone());
            SpanContext::from_span(&parent).unwrap().span_id
        });
        fastrace::flush();
        let mut records = spans.lock();
        assert_eq!(records.len(), 6);
        for parent in parents {
            let local = records.iter().find(|r| r.parent_id == parent).unwrap();
            assert_eq!(local.properties, [("key".into(), "value".into())]);
            assert_eq!(local.events.len(), 1);
            assert_eq!(local.events[0].name, "done");
            assert_eq!(local.links, [link]);
        }
        records.clear();
    }
}

#[test]
#[serial]
fn successive_roots_keep_late_children_and_cancellation_separate() {
    let (reporter, spans) = TestReporter::new();
    fastrace::set_reporter(reporter, Config::default());
    let first = Span::root("first", SpanContext::random());
    let original = SpanContext::from_span(&first).unwrap();
    let late = Span::enter_with_parent("late", &first);
    drop(first);
    fastrace::flush();
    let canceled = Span::root("canceled", SpanContext::random());
    let pending = Span::enter_with_parent("pending", &canceled);
    canceled.cancel();
    drop(canceled);
    for _ in 0..32 {
        let root = Span::root("next", SpanContext::random());
        let parent = SpanContext::from_span(&root).unwrap();
        let _guard = root.set_local_parent();
        assert_eq!(SpanContext::current_local_parent(), Some(parent));
        drop(Span::enter_with_local_parent("child"));
    }
    thread::spawn(move || {
        drop(pending);
        drop(late);
    })
    .join()
    .unwrap();
    fastrace::flush();
    let records = spans.lock();
    assert_eq!(records.len(), 66);
    let late = records.iter().find(|s| s.name == "late").unwrap();
    assert_eq!(late.parent_id, original.span_id);
    assert_eq!(late.trace_id, original.trace_id);
    let mut roots = 0;
    for root in records.iter().filter(|r| r.name == "next") {
        roots += 1;
        let child = records
            .iter()
            .find(|s| s.parent_id == root.span_id)
            .unwrap();
        assert_eq!(child.name, "child");
        assert_eq!(child.trace_id, root.trace_id);
    }
    assert_eq!(roots, 32);
}

#[test]
#[serial]
fn root_and_late_child_keep_items_in_the_same_flush() {
    let (reporter, spans) = TestReporter::new();
    fastrace::set_reporter(
        reporter,
        Config::default().report_interval(Duration::from_secs(60)),
    );
    fastrace::flush();
    let root = Span::root("root", SpanContext::random());
    let child = Span::enter_with_parent("child", &root);
    let link = SpanContext::random();
    child.add_link(link);
    child.add_event(Event::new("child event"));
    child.add_property(|| ("key", "value"));
    root.add_event(Event::new("first"));
    let guard = root.set_local_parent();
    LocalSpan::add_event(Event::new("last"));
    drop(root);
    drop(guard);
    drop(child);
    fastrace::flush();
    let spans = spans.lock();
    assert_eq!(spans.len(), 2);
    let root = spans.iter().find(|s| s.name == "root").unwrap();
    let child = spans.iter().find(|s| s.name == "child").unwrap();
    assert_eq!(child.links, [link]);
    assert_eq!(child.properties, [("key".into(), "value".into())]);
    assert_eq!(child.events.len(), 1);
    assert_eq!(child.events[0].name, "child event");
    assert_eq!(root.events.len(), 2);
    assert_eq!(root.events[0].name, "first");
    assert_eq!(root.events[1].name, "last");
}

#[test]
#[serial]
fn span_survives_unwinding() {
    let (reporter, spans) = TestReporter::new();
    fastrace::set_reporter(reporter, Config::default());
    let root = Span::root("root", SpanContext::random());
    let result = std::panic::catch_unwind(|| {
        let _child = Span::enter_with_parent("child", &root);
        panic!("interrupted");
    });
    assert!(result.is_err());
    root.add_event(Event::new("recovered"));
    std::panic::catch_unwind(move || drop(root)).unwrap();
    fastrace::flush();
    let spans = spans.lock();
    assert_eq!(spans.len(), 2);
    let root = spans.iter().find(|s| s.name == "root").unwrap();
    assert_eq!(root.events[0].name, "recovered");
}

#[test]
#[serial]
fn replacing_a_panicking_reporter_recovers_flush() {
    struct Fail;
    impl Reporter for Fail {
        fn report(&mut self, spans: Vec<SpanRecord>) {
            assert!(spans.is_empty(), "report failed");
        }
    }

    let config = Config::default().report_interval(Duration::from_secs(60));
    fastrace::set_reporter(Fail, config);
    fastrace::flush();
    drop(Span::root("before", SpanContext::random()));
    let failure = std::panic::catch_unwind(fastrace::flush).unwrap_err();
    let (reporter, spans) = TestReporter::new();
    fastrace::set_reporter(reporter, config);
    drop(Span::root("after", SpanContext::random()));
    fastrace::flush();
    assert_eq!(failure.downcast_ref::<&str>(), Some(&"report failed"));
    let spans = spans.lock();
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].name, "after");
}

#[test]
#[serial]
fn truncation_keeps_ancestors_and_root_items() {
    let (reporter, spans) = TestReporter::new();
    fastrace::set_reporter(reporter, Config::default());
    let root = Span::root("root", SpanContext::random());
    let handler = Span::enter_with_parent("handler", &root);
    let query = Span::enter_with_parent("query", &handler);
    for _ in 0..TRACE_CAPACITY {
        drop(Span::enter_with_parent("row", &query));
    }
    drop(query);
    drop(handler);
    root.add_event(Event::new("timeout"));
    root.add_property(|| ("status", "500"));
    root.add_event(Event::new("failed"));
    drop(root);
    fastrace::flush();
    let records = spans.lock();
    assert_eq!(records.len(), TRACE_CAPACITY - 3);
    let root = records.iter().find(|s| s.name == "root").unwrap();
    assert_eq!(root.properties, [("status".into(), "500".into())]);
    assert_eq!(root.events[0].name, "timeout");
    assert_eq!(root.events[1].name, "failed");
    let handler = records.iter().find(|s| s.name == "handler").unwrap();
    let query = records.iter().find(|s| s.name == "query").unwrap();
    assert_eq!(handler.parent_id, root.span_id);
    assert_eq!(query.parent_id, handler.span_id);
    assert_eq!(
        records
            .iter()
            .filter(|s| s.name == "row" && s.parent_id == query.span_id)
            .count(),
        TRACE_CAPACITY - 6
    );
}

#[test]
#[serial]
fn root_events_keep_their_order_while_parents_finish() {
    let (reporter, spans) = TestReporter::new();
    fastrace::set_reporter(reporter, Config::default());
    let root = root_with_room(4);
    let parent = Span::enter_with_parent("parent", &root);
    drop(Span::enter_with_parent("first", &parent));
    root.add_event(Event::new("start"));
    drop(Span::enter_with_parent("second", &parent));
    root.add_event(Event::new("timeout"));
    drop(parent);
    root.add_event(Event::new("failed"));
    root.add_event(Event::new("excess"));
    drop(root);
    fastrace::flush();
    let records = spans.lock();
    assert_eq!(records.len(), 2);
    let root = records.iter().find(|s| s.name == "root").unwrap();
    let parent = records.iter().find(|s| s.name == "parent").unwrap();
    assert_eq!(parent.parent_id, root.span_id);
    let events: Vec<_> = root.events.iter().map(|e| e.name.as_ref()).collect();
    assert_eq!(events, ["start", "timeout", "failed"]);
}

#[test]
#[serial]
fn mixed_children_keep_their_local_ancestors() {
    let (reporter, spans) = TestReporter::new();
    fastrace::set_reporter(reporter, Config::default());
    let root = root_with_room(ROOT_RESERVE + 3);
    let guard = root.set_local_parent();
    let outer = LocalSpan::enter_with_local_parent("outer");
    let inner = LocalSpan::enter_with_local_parent("inner");
    for _ in 0..10 {
        drop(Span::enter_with_local_parent("child"));
    }
    drop(inner);
    drop(outer);
    drop(guard);
    drop(root);
    fastrace::flush();
    let records = spans.lock();
    assert_eq!(records.len(), 4);
    let mut current = records.iter().find(|s| s.name == "child").unwrap();
    for name in ["inner", "outer", "root"] {
        current = records
            .iter()
            .find(|s| s.span_id == current.parent_id)
            .unwrap();
        assert_eq!(current.name, name);
    }
}

#[test]
#[serial]
fn concurrent_children_reserve_their_late_parent_once() {
    let (reporter, spans) = TestReporter::new();
    fastrace::set_reporter(reporter, Config::default());
    let root = root_with_room(ROOT_RESERVE + 4);
    let parent = Span::enter_with_parent("parent", &root);
    let barrier = std::sync::Barrier::new(8);
    thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                barrier.wait();
                drop(Span::enter_with_parent("child", &parent));
            });
        }
    });
    drop(root);
    fastrace::flush();
    drop(parent);
    fastrace::flush();
    let records = spans.lock();
    assert_eq!(records.len(), 5);
    let parent = records.iter().find(|s| s.name == "parent").unwrap();
    assert_eq!(
        records
            .iter()
            .filter(|s| s.parent_id == parent.span_id)
            .count(),
        3
    );
}

#[test]
#[serial]
fn unsampled_spans_propagate_context_without_recording() {
    let (reporter, spans) = TestReporter::new();
    fastrace::set_reporter(reporter, Config::default());
    let root = Span::root("root", SpanContext::random().sampled(false));
    assert!(!SpanContext::from_span(&root).unwrap().sampled);
    check_unrecorded_context(root);
    fastrace::flush();
    assert!(spans.lock().is_empty());
}

fn check_unrecorded_context(root: Span) {
    let unused = || -> (&'static str, &'static str) { panic!("unexpected property") };
    let root = root.with_property(unused);
    root.add_property(unused);
    drop(Span::enter_with_parent("child", &root).with_property(unused));
    let _guard = root.set_local_parent();
    let parent = SpanContext::from_span(&root).unwrap();
    assert_eq!(SpanContext::current_local_parent(), Some(parent));
    {
        let _local = LocalSpan::enter_with_local_parent("child").with_property(unused);
        LocalSpan::add_property(unused);
        let inner = SpanContext::current_local_parent().unwrap();
        assert_eq!(inner.trace_id, parent.trace_id);
        assert_eq!(inner.sampled, parent.sampled);
        assert_eq!(inner.span_id != parent.span_id, parent.sampled);
        let child = Span::enter_with_local_parent("nested").with_property(unused);
        assert_eq!(
            SpanContext::from_span(&child).unwrap().trace_id,
            parent.trace_id
        );
    }
    assert_eq!(SpanContext::current_local_parent(), Some(parent));
}

fn local_batch(count: usize) -> LocalSpans {
    let collector = LocalCollector::start();
    for _ in 0..count {
        drop(LocalSpan::enter_with_local_parent("local"));
    }
    collector.collect()
}

#[test]
#[serial]
fn long_traces_leave_room_for_short_requests() {
    let (reporter, spans) = TestReporter::new();
    fastrace::set_reporter(reporter, Config::default());
    for (count, size) in [(16, TRACE_CAPACITY), (9_600, 40)] {
        let batch = local_batch(size);
        let mut active = Vec::with_capacity(count);
        for _ in 0..count {
            let root = Span::root("long", SpanContext::random());
            root.push_child_spans(batch.clone());
            active.push(root);
        }
        let request = Span::root("request", SpanContext::random());
        let handler = Span::enter_with_parent("handler", &request);
        for _ in 0..100 {
            drop(Span::enter_with_parent("query", &handler));
        }
        drop(handler);
        request.add_property(|| ("status", "200"));
        drop(request);
        fastrace::flush();
        for root in active {
            root.cancel();
        }
        let mut records = spans.lock();
        assert_eq!(records.len(), 102);
        let request = records.iter().find(|s| s.name == "request").unwrap();
        assert_eq!(request.properties, [("status".into(), "200".into())]);
        let handler = records.iter().find(|s| s.name == "handler").unwrap();
        assert_eq!(handler.parent_id, request.span_id);
        assert_eq!(
            records
                .iter()
                .filter(|s| s.parent_id == handler.span_id)
                .count(),
            100
        );
        records.clear();
    }
}

#[test]
#[serial]
fn full_local_and_async_traces_keep_root_status() {
    let (reporter, spans) = TestReporter::new();
    fastrace::set_reporter(reporter, Config::default());
    for local in [true, false] {
        let root = Span::root("root", SpanContext::random());
        root.add_event(Event::new("start"));
        if local {
            let _guard = root.set_local_parent();
            for _ in 0..11_000 {
                drop(LocalSpan::enter_with_local_parent("child"));
            }
        } else {
            for _ in 0..11_000 {
                let span = Span::enter_with_parent("child", &root);
                pollster::block_on(async {}.in_span(span));
            }
        }
        root.add_property(|| ("status", "500"));
        root.add_event(Event::new("failed"));
        let link = SpanContext::random();
        root.add_link(link);
        drop(root);
        fastrace::flush();
        let mut records = spans.lock();
        assert_eq!(records.len(), TRACE_CAPACITY - 4);
        let root = records.iter().find(|s| s.name == "root").unwrap();
        assert_eq!(root.properties, [("status".into(), "500".into())]);
        assert_eq!(root.events[0].name, "start");
        assert_eq!(root.events[1].name, "failed");
        assert_eq!(root.links, [link]);
        records.clear();
    }
}

#[test]
#[serial]
fn large_batches_wake_the_reporter_before_the_interval() {
    let (received, _resume) = gated_reporter();
    let batch = local_batch(200);
    for _ in 0..2 {
        for _ in 0..400 {
            let root = Span::root("request", SpanContext::random());
            root.push_child_spans(batch.clone());
        }
        let first = received.recv_timeout(Duration::from_secs(10)).unwrap();
        fastrace::flush();
        assert_eq!(
            first.len() + received.try_iter().flatten().count(),
            400 * 201
        );
    }
}

#[test]
#[serial]
fn blocked_reporter_bounds_queued_entries() {
    let (received, resume) = gated_reporter();
    drop(Span::root("gate", SpanContext::random()));
    let flush = thread::spawn(fastrace::flush);
    received.recv_timeout(Duration::from_secs(15)).unwrap();
    let batch = local_batch(1023);
    for _ in 0..512 {
        let root = Span::root("request", SpanContext::random());
        root.push_child_spans(batch.clone());
    }
    resume.send(()).unwrap();
    flush.join().unwrap();
    fastrace::flush();
    let mut records = 0;
    let mut roots = 0;
    for batch in received.try_iter() {
        records += batch.len();
        roots += batch.iter().filter(|s| s.name == "request").count();
    }
    assert_eq!(records, TRACE_CAPACITY * 16);
    assert_eq!(records, roots * 1024);
    drop(Span::root("recovered", SpanContext::random()));
    fastrace::flush();
    assert_eq!(received.try_iter().flatten().count(), 1);
}
