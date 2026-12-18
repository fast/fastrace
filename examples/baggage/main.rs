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
use fastrace::collector::ConsoleReporter;
use fastrace::prelude::*;

#[tokio::main]
async fn main() {
    fastrace::set_reporter(ConsoleReporter, Config::default());

    let request = Baggage::from([
        ("request_id", "007"),
        ("region", "west"),
        ("route", "internal"),
    ]);
    request
        .scope_async(async {
            let root = Span::root("request", SpanContext::random())
                .with_baggage_properties(&["request_id"]);
            let worker = Span::enter_with_parent("worker", &root);

            // The child needs both the trace parent and the request snapshot.
            let task = Baggage::current().scope_async(lookup().in_span(worker));
            tokio::spawn(task).await.unwrap();
        })
        .await;

    fastrace::flush();
}

async fn lookup() {
    tokio::task::yield_now().await;
    let _span = LocalSpan::enter_with_local_parent("lookup").with_baggage_properties(&["region"]);
}
