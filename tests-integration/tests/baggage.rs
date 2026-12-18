// Copyright 2024 FastLabs Developers
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use fastrace::Baggage;
use fastrace::collector::Config;
use fastrace::collector::TestReporter;
use fastrace::prelude::*;

#[tokio::test]
async fn baggage_is_propagated_separately_and_recorded_only_on_selected_spans() {
    let (reporter, collected) = TestReporter::new();
    fastrace::set_reporter(reporter, Config::default());

    let request = Baggage::from_header("region=west,request_id=007;source=edge,private=secret");
    let root = request.scope(|| {
        Span::root("request", SpanContext::random())
            .with_property(|| ("method", "GET"))
            .with_baggage_properties(&["request_id", "missing"])
    });
    let worker = Span::enter_with_parent("worker", &root);
    let work = async {
        tokio::task::yield_now().await;
        let _local =
            LocalSpan::enter_with_local_parent("lookup").with_baggage_properties(&["region"]);
    };
    tokio::spawn(request.scope_async(work.in_span(worker)))
        .await
        .unwrap();
    drop(root);

    let unsampled = Baggage::from([("request_id", "008")]);
    unsampled.scope(|| {
        let root = Span::root("unsampled", SpanContext::random().sampled(false))
            .with_baggage_properties(&["request_id"]);
        let _parent = root.set_local_parent();
        let _local = LocalSpan::enter_with_local_parent("unsampled child")
            .with_baggage_properties(&["request_id"]);
        assert_eq!(Baggage::current().get("request_id"), Some("008"));
    });

    fastrace::flush();
    let spans = collected.lock();
    let find = |name: &str| spans.iter().find(|span| span.name == name).unwrap();
    let root = find("request");
    let worker = find("worker");
    let lookup = find("lookup");
    assert_eq!(spans.len(), 3);
    assert_eq!(
        root.properties,
        [
            ("method".into(), "GET".into()),
            ("request_id".into(), "007".into()),
        ]
    );
    assert_eq!(worker.parent_id, root.span_id);
    assert!(worker.properties.is_empty());
    assert_eq!(lookup.parent_id, worker.span_id);
    assert_eq!(lookup.properties, [("region".into(), "west".into())]);
}
