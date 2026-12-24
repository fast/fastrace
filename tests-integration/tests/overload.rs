// Copyright 2026 FastLabs Developers. Licensed under Apache-2.0.

use std::sync::mpsc;
use std::time::Duration;

use fastrace::Span;
use fastrace::collector::Config;
use fastrace::collector::Reporter;
use fastrace::collector::SpanContext;
use fastrace::collector::SpanRecord;

const TIMEOUT: Duration = Duration::from_secs(30);

struct GatedReporter {
    reports: mpsc::Sender<SpanRecord>,
    release: mpsc::Receiver<()>,
}

impl Reporter for GatedReporter {
    fn report(&mut self, spans: Vec<SpanRecord>) {
        for span in spans {
            let gate = span.name == "gate";
            self.reports.send(span).unwrap();
            if gate {
                self.release.recv_timeout(TIMEOUT).unwrap();
            }
        }
    }
}

#[test]
fn a_stalled_reporter_does_not_leave_a_producer_backlog() {
    let (reports, received) = mpsc::channel();
    let (resume, release) = mpsc::channel();
    fastrace::set_reporter(GatedReporter { reports, release }, Config::default());
    let root = |name| Span::root(name, SpanContext::random());
    let names = || received.try_iter().map(|s| s.name).collect::<Vec<_>>();

    drop(root("gate"));
    let flush = std::thread::spawn(fastrace::flush);
    received.recv_timeout(TIMEOUT).unwrap();

    // Saturate the ring after admitting two roots that still need cleanup.
    let canceled = root("canceled");
    let admitted = root("admitted");
    drop(Span::enter_with_parent("buffered", &admitted));
    let late = Span::enter_with_parent("late", &admitted);
    for _ in 0..20_000 {
        drop(root("burst"));
    }
    canceled.cancel();
    drop(admitted);
    let context = SpanContext::random();
    let rejected = Span::root("rejected", context);
    let propagated = SpanContext::from_span(&rejected).unwrap();
    assert_eq!(propagated.trace_id, context.trace_id);
    assert_eq!(propagated.sampled, context.sampled);

    resume.send(()).unwrap();
    flush.join().unwrap();
    fastrace::flush();
    let burst = names();
    assert!((1..20_000).contains(&burst.len()));
    assert!(burst.iter().all(|name| name == "burst"));

    // A late child is reported separately only if the admitted root was cleaned up.
    drop(Span::enter_with_parent("child", &rejected));
    drop(rejected);
    drop(canceled);
    drop(root("recovered"));
    drop(late);
    fastrace::flush();
    let mut reported = names();
    reported.sort();
    assert_eq!(reported, ["late", "recovered"]);
}
