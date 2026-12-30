// Copyright 2020 TiKV Project Authors. Licensed under Apache-2.0.

use std::borrow::Cow;
use std::cell::RefCell;
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use fastant::Instant;

use crate::Event;
use crate::collector::SpanContext;
use crate::collector::SpanId;
use crate::collector::SpanSet;
use crate::collector::TraceId;
use crate::collector::trace::Charge;
use crate::collector::trace::Trace;
use crate::local::LocalCollector;
use crate::local::LocalSpans;
use crate::local::local_collector::LocalSpansInner;
use crate::local::local_span_line::Target;
use crate::local::local_span_stack::LOCAL_SPAN_STACK;
use crate::local::local_span_stack::LocalSpanStack;
use crate::local::raw_span::RawKind;
use crate::local::raw_span::RawSpan;
use crate::util::Properties;

/// A thread-safe span.
#[must_use]
#[derive(Default)]
pub struct Span {
    #[cfg(feature = "enable")]
    pub(crate) inner: Option<SpanInner>,
}

pub(crate) struct SpanInner {
    trace_id: TraceId,
    id: SpanId,
    parent_id: SpanId,
    begin_instant: Instant,
    name: Cow<'static, str>,
    properties: Properties,
    links: Vec<SpanContext>,
    is_root: bool,
    reserved: AtomicBool,
    is_sampled: bool,
    trace: Option<Arc<Trace>>,
}

impl fmt::Debug for Span {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Span")
    }
}

impl Span {
    /// Create a place-holder span that never starts recording.
    ///
    /// # Examples
    ///
    /// ```
    /// use fastrace::prelude::*;
    ///
    /// let root = Span::noop();
    /// ```
    #[inline]
    pub fn noop() -> Self {
        Self {
            #[cfg(feature = "enable")]
            inner: None,
        }
    }

    /// Create a new trace and return its root span.
    ///
    /// Once dropped, the root span automatically submits all associated child spans to the
    /// reporter.
    ///
    /// # Examples
    ///
    /// ```
    /// use fastrace::prelude::*;
    ///
    /// let root = Span::root("root", SpanContext::random());
    /// ```
    #[inline]
    pub fn root(name: impl Into<Cow<'static, str>>, parent: SpanContext) -> Self {
        #[cfg(not(feature = "enable"))]
        {
            Self::noop()
        }

        #[cfg(feature = "enable")]
        {
            let id = SpanId::next_id();
            let trace = if parent.sampled {
                Trace::start(parent.trace_id, id)
            } else {
                None
            };
            Self::new(id, parent, true, name, trace)
        }
    }

    /// Create a new child span associated with the specified parent span.
    ///
    /// # Examples
    ///
    /// ```
    /// use fastrace::prelude::*;
    ///
    /// let root = Span::root("root", SpanContext::random());
    ///
    /// let child = Span::enter_with_parent("child", &root);
    #[inline(always)]
    pub fn enter_with_parent(name: impl Into<Cow<'static, str>>, parent: &Span) -> Self {
        #[cfg(not(feature = "enable"))]
        {
            Self::noop()
        }

        #[cfg(feature = "enable")]
        {
            match &parent.inner {
                Some(inner) => Self::new(
                    SpanId::next_id(),
                    inner.context(),
                    false,
                    name,
                    inner.for_children().cloned(),
                ),
                None => Span::noop(),
            }
        }
    }

    /// Create a new child span associated with multiple parent spans.
    ///
    /// This API is deprecated. The first non-noop parent becomes the primary parent; any additional
    /// parents are attached as links.
    ///
    /// Use [`Span::enter_with_parent`] plus [`Span::with_link`] instead.
    ///
    /// # Examples
    ///
    /// ```
    /// use fastrace::prelude::*;
    ///
    /// let parent1 = Span::root("parent1", SpanContext::random());
    /// let parent2 = Span::root("parent2", SpanContext::random());
    ///
    /// let child = Span::enter_with_parent("child", &parent1)
    ///     .with_link(SpanContext::from_span(&parent2).unwrap());
    #[inline]
    #[deprecated(
        note = "Multiple-parent spans are deprecated. Use `enter_with_parent` and link other parents with `with_link`."
    )]
    pub fn enter_with_parents<'a>(
        name: impl Into<Cow<'static, str>>,
        parents: impl IntoIterator<Item = &'a Span>,
    ) -> Self {
        #[cfg(not(feature = "enable"))]
        {
            Self::noop()
        }

        #[cfg(feature = "enable")]
        {
            let mut main: Option<&Span> = None;
            let mut links = Vec::new();
            for parent in parents.into_iter() {
                if parent.inner.is_none() {
                    continue;
                }

                if main.is_none() {
                    main = Some(parent);
                } else if let Some(ctx) = SpanContext::from_span(parent) {
                    links.push(ctx);
                }
            }

            let Some(main) = main else {
                return Self::noop();
            };

            let mut span = Self::enter_with_parent(name, main);
            for link in links {
                span = span.with_link(link);
            }

            span
        }
    }

    /// Create a new child span associated with the current local span in the current thread.
    ///
    /// If no local span is active, this function returns a no-op span.
    ///
    /// # Examples
    ///
    /// ```
    /// use fastrace::prelude::*;
    ///
    /// let root = Span::root("root", SpanContext::random());
    /// let _g = root.set_local_parent();
    ///
    /// let child = Span::enter_with_local_parent("child");
    /// ```
    #[inline]
    pub fn enter_with_local_parent(name: impl Into<Cow<'static, str>>) -> Self {
        #[cfg(not(feature = "enable"))]
        {
            Self::noop()
        }

        #[cfg(feature = "enable")]
        {
            LOCAL_SPAN_STACK
                .try_with(move |stack| Self::enter_with_stack(name, &mut (*stack).borrow_mut()))
                .unwrap_or_default()
        }
    }

    /// Sets the current `Span` as the local parent for the current thread.
    ///
    /// This method is used to establish a `Span` as the local parent within the current scope.
    ///
    /// A local parent is necessary for creating a [`LocalSpan`] using
    /// [`LocalSpan::enter_with_local_parent()`]. If no local parent is set,
    /// `enter_with_local_parent()` will not perform any action.
    ///
    /// # Examples
    ///
    /// ```
    /// use fastrace::prelude::*;
    ///
    /// let root = Span::root("root", SpanContext::random());
    /// let _guard = root.set_local_parent(); // root is now the local parent
    ///
    /// // Now we can create a LocalSpan with root as the local parent.
    /// let _span = LocalSpan::enter_with_local_parent("a child span");
    /// ```
    ///
    /// [`LocalSpan`]: crate::local::LocalSpan
    /// [`LocalSpan::enter_with_local_parent()`]: crate::local::LocalSpan::enter_with_local_parent
    #[inline]
    pub fn set_local_parent(&self) -> LocalParentGuard {
        #[cfg(not(feature = "enable"))]
        {
            LocalParentGuard::noop()
        }

        #[cfg(feature = "enable")]
        {
            LOCAL_SPAN_STACK
                .try_with(|s| self.attach_into_stack(s))
                .unwrap_or_default()
        }
    }

    /// Add a single property to the `Span` and return the modified `Span`.
    ///
    /// A property is an arbitrary key-value pair associated with a span.
    ///
    /// # Examples
    ///
    /// ```
    /// use fastrace::prelude::*;
    ///
    /// let root = Span::root("root", SpanContext::random()).with_property(|| ("key", "value"));
    /// ```
    #[inline]
    pub fn with_property<K, V, F>(self, property: F) -> Self
    where
        K: Into<Cow<'static, str>>,
        V: Into<Cow<'static, str>>,
        F: FnOnce() -> (K, V),
    {
        self.with_properties(|| [property()])
    }

    /// Add multiple properties to the `Span` and return the modified `Span`.
    ///
    /// # Examples
    ///
    /// ```
    /// use fastrace::prelude::*;
    ///
    /// let root = Span::root("root", SpanContext::random())
    ///     .with_properties(|| [("key1", "value1"), ("key2", "value2")]);
    /// ```
    #[inline]
    pub fn with_properties<K, V, I, F>(mut self, properties: F) -> Self
    where
        K: Into<Cow<'static, str>>,
        V: Into<Cow<'static, str>>,
        I: IntoIterator<Item = (K, V)>,
        F: FnOnce() -> I,
    {
        #[cfg(feature = "enable")]
        if let Some(inner) = self.inner.as_mut()
            && inner.trace.is_some()
        {
            inner.add_properties(properties);
        }
        self
    }

    /// Add a single property to the `Span`.
    ///
    /// A property is an arbitrary key-value pair associated with a span.
    ///
    /// # Examples
    ///
    /// ```
    /// use fastrace::prelude::*;
    ///
    /// let root = Span::root("root", SpanContext::random());
    ///
    /// root.add_property(|| ("key", "value"));
    /// ```
    #[inline]
    pub fn add_property<K, V, F>(&self, property: F)
    where
        K: Into<Cow<'static, str>>,
        V: Into<Cow<'static, str>>,
        F: FnOnce() -> (K, V),
    {
        self.add_properties(move || [property()])
    }

    /// Add multiple properties to the `Span`.
    ///
    /// # Examples
    ///
    /// ```
    /// use fastrace::prelude::*;
    ///
    /// let root = Span::root("root", SpanContext::random());
    ///
    /// root.add_properties(|| [("key1", "value1"), ("key2", "value2")]);
    /// ```
    #[inline]
    pub fn add_properties<K, V, I, F>(&self, properties: F)
    where
        K: Into<Cow<'static, str>>,
        V: Into<Cow<'static, str>>,
        I: IntoIterator<Item = (K, V)>,
        F: FnOnce() -> I,
    {
        #[cfg(feature = "enable")]
        self.add_item(RawKind::Properties, "".into(), |span| {
            span.properties
                .extend(properties().into_iter().map(|(k, v)| (k.into(), v.into())));
        });
    }

    /// Adds an event to the `Span`.
    ///
    /// # Examples
    ///
    /// ```
    /// use fastrace::prelude::*;
    ///
    /// let root = Span::root("root", SpanContext::random());
    ///
    /// root.add_event(Event::new("event"));
    /// ```
    #[inline]
    pub fn add_event(&self, event: Event) {
        #[cfg(feature = "enable")]
        self.add_item(RawKind::Event, event.name, |span| {
            span.properties = event.properties
        });
    }

    /// Adds a link to another span context and returns the modified `Span`.
    ///
    /// Links allow a span to reference additional related spans without establishing
    /// a strict parent-child relationship.
    ///
    /// # Examples
    ///
    /// ```
    /// use fastrace::prelude::*;
    ///
    /// let root = Span::root("root", SpanContext::random());
    /// let other = Span::root("other", SpanContext::random());
    /// let link = SpanContext::from_span(&other).unwrap();
    ///
    /// let _span = Span::enter_with_parent("child", &root).with_link(link);
    /// ```
    #[inline]
    pub fn with_link(mut self, link: SpanContext) -> Self {
        #[cfg(feature = "enable")]
        if let Some(inner) = self.inner.as_mut()
            && inner.trace.is_some()
        {
            inner.add_link(link);
        }
        self
    }

    /// Adds a link to another span context after the span has been created.
    ///
    /// # Examples
    ///
    /// ```
    /// use fastrace::prelude::*;
    ///
    /// let root = Span::root("root", SpanContext::random());
    /// let other = Span::root("other", SpanContext::random());
    /// let link = SpanContext::from_span(&other).unwrap();
    ///
    /// let child = Span::enter_with_parent("child", &root);
    /// child.add_link(link);
    /// ```
    #[inline]
    pub fn add_link(&self, link: SpanContext) {
        #[cfg(feature = "enable")]
        self.add_item(RawKind::Link, "".into(), |span| span.links.push(link));
    }

    /// Attach a collection of [`LocalSpan`] instances as child spans to the current span.
    ///
    /// This method allows you to associate previously collected `LocalSpan` instances with the
    /// current span. This is particularly useful when the `LocalSpan` instances were initiated
    /// before their parent span, and were collected manually using a [`LocalCollector`].
    ///
    /// # Examples
    ///
    /// ```
    /// use fastrace::local::LocalCollector;
    /// use fastrace::prelude::*;
    ///
    /// // Collect local spans manually without a parent
    /// let collector = LocalCollector::start();
    /// let span = LocalSpan::enter_with_local_parent("a child span");
    /// drop(span);
    /// let local_spans = collector.collect();
    ///
    /// // Attach the local spans to a parent
    /// let root = Span::root("root", SpanContext::random());
    /// root.push_child_spans(local_spans);
    /// ```
    ///
    /// [`LocalSpan`]: crate::local::LocalSpan
    /// [`LocalSpans`]: crate::local::LocalSpans
    /// [`LocalCollector`]: crate::local::LocalCollector
    #[inline]
    pub fn push_child_spans(&self, local_spans: LocalSpans) {
        #[cfg(feature = "enable")]
        {
            if let Some(inner) = self.inner.as_ref() {
                inner.push_child_spans(local_spans.inner)
            }
        }
    }

    /// Returns the elapsed time since the span was created. If the `Span` is a noop span,
    /// this function will return `None`.
    ///
    /// # Examples
    ///
    /// ```
    /// use fastrace::prelude::*;
    /// use std::time::Duration;
    ///
    /// let root = Span::root("root", SpanContext::random());
    ///
    /// // ...
    ///
    /// if root
    ///     .elapsed()
    ///     .map(|elapsed| elapsed < Duration::from_secs(1))
    ///     .unwrap_or(false)
    /// {
    ///     root.cancel();
    /// }
    #[inline]
    pub fn elapsed(&self) -> Option<Duration> {
        #[cfg(feature = "enable")]
        if let Some(inner) = self.inner.as_ref() {
            return Some(inner.begin_instant.elapsed());
        }

        None
    }

    /// Dismisses the trace, preventing the reporting of any span records associated with it.
    ///
    /// This is particularly useful when focusing on the tail latency of a program. For instant,
    /// you can dismiss all traces finishes within the 99th percentile.
    ///
    /// # Note
    ///
    /// This method only dismisses the entire trace when called on the root span.
    /// If called on a non-root span, it will do nothing.
    ///
    /// # Examples
    ///
    /// ```
    /// use fastrace::prelude::*;
    ///
    /// let root = Span::root("root", SpanContext::random());
    ///
    /// root.cancel();
    /// ```
    #[inline]
    pub fn cancel(&self) {
        #[cfg(feature = "enable")]
        if let Some(inner) = &self.inner
            && inner.is_root
            && let Some(trace) = &inner.trace
        {
            trace.cancel();
        }
    }
}

#[cfg(feature = "enable")]
impl Span {
    #[inline]
    fn add_item(&self, kind: RawKind, name: Cow<'static, str>, init: impl FnOnce(&mut RawSpan)) {
        let Some(inner) = &self.inner else { return };
        let Some(trace) = inner.for_children() else {
            return;
        };
        let mut item = RawSpan::begin_with(SpanId::next_id(), None, Instant::now(), name, kind);
        init(&mut item);
        let charge = if inner.is_root {
            Charge::RootItem
        } else {
            Charge::Child
        };
        trace.push(inner.id, item, charge);
    }

    #[inline]
    fn new(
        span_id: SpanId,
        parent: SpanContext,
        is_root: bool,
        name: impl Into<Cow<'static, str>>,
        trace: Option<Arc<Trace>>,
    ) -> Self {
        Self {
            inner: Some(SpanInner {
                trace_id: parent.trace_id,
                id: span_id,
                parent_id: parent.span_id,
                begin_instant: Instant::now(),
                name: name.into(),
                properties: Vec::new(),
                links: Vec::new(),
                is_root,
                reserved: AtomicBool::new(false),
                is_sampled: parent.sampled,
                trace,
            }),
        }
    }

    pub(crate) fn enter_with_stack(
        name: impl Into<Cow<'static, str>>,
        stack: &mut LocalSpanStack,
    ) -> Self {
        let Some(line) = stack.current_span_line() else {
            return Self::noop();
        };
        let Some(parent) = line.current_parent() else {
            return Self::noop();
        };
        Span::new(SpanId::next_id(), parent, false, name, line.for_children())
    }

    pub(crate) fn attach_into_stack(
        &self,
        stack: &Rc<RefCell<LocalSpanStack>>,
    ) -> LocalParentGuard {
        self.inner
            .as_ref()
            .map(move |inner| inner.capture_local_spans(stack.clone()))
            .unwrap_or_else(LocalParentGuard::noop)
    }
}

#[cfg(feature = "enable")]
impl SpanInner {
    #[inline(always)]
    fn for_children(&self) -> Option<&Arc<Trace>> {
        let trace = self.trace.as_ref()?;
        if self.is_root
            || self.reserved.load(Ordering::Relaxed)
            || trace.reserve_parent(&self.reserved)
        {
            return Some(trace);
        }
        None
    }

    #[inline]
    fn add_properties<K, V, I, F>(&mut self, properties: F)
    where
        K: Into<Cow<'static, str>>,
        V: Into<Cow<'static, str>>,
        I: IntoIterator<Item = (K, V)>,
        F: FnOnce() -> I,
    {
        self.properties
            .extend(properties().into_iter().map(|(k, v)| (k.into(), v.into())));
    }

    #[inline]
    fn add_link(&mut self, link: SpanContext) {
        self.links.push(link);
    }

    #[inline]
    fn capture_local_spans(&self, stack: Rc<RefCell<LocalSpanStack>>) -> LocalParentGuard {
        let target = match self.for_children() {
            Some(trace) => Target::Record {
                trace: trace.clone(),
                reserved: 0,
            },
            None => Target::Context,
        };
        let collector = LocalCollector::new(Some(self.context()), target, stack);

        LocalParentGuard {
            inner: Some(collector),
        }
    }

    #[inline]
    fn push_child_spans(&self, local_spans: Arc<LocalSpansInner>) {
        if local_spans.spans.is_empty() {
            return;
        }

        if let Some(trace) = self.for_children() {
            trace.submit(self.id, SpanSet::SharedLocalSpans(local_spans), 0);
        }
    }

    #[inline]
    pub(crate) fn context(&self) -> SpanContext {
        SpanContext {
            trace_id: self.trace_id,
            span_id: self.id,
            sampled: self.is_sampled,
        }
    }
}

impl Drop for Span {
    #[inline]
    fn drop(&mut self) {
        #[cfg(feature = "enable")]
        if let Some(SpanInner {
            id,
            begin_instant,
            name,
            properties,
            links,
            parent_id,
            is_root,
            reserved,
            trace: Some(trace),
            ..
        }) = self.inner.take()
        {
            let raw_span = RawSpan {
                id,
                begin_instant,
                name,
                properties,
                links,
                parent_id: None,
                end_instant: Instant::now(),
                raw_kind: RawKind::Span,
            };
            if is_root {
                trace.finish(parent_id, raw_span);
            } else {
                let charge = if reserved.into_inner() {
                    Charge::Reserved
                } else {
                    Charge::Child
                };
                trace.push(parent_id, raw_span, charge);
            }
        }
    }
}

/// A guard created by [`Span::set_local_parent()`].
#[derive(Default)]
pub struct LocalParentGuard {
    #[cfg(feature = "enable")]
    inner: Option<LocalCollector>,
}

impl LocalParentGuard {
    pub(crate) fn noop() -> LocalParentGuard {
        LocalParentGuard::default()
    }
}

impl Drop for LocalParentGuard {
    fn drop(&mut self) {
        #[cfg(feature = "enable")]
        if let Some(collector) = self.inner.take() {
            let (spans, parent, target) = collector.finish();
            if !spans.spans.is_empty()
                && let (Some(parent), Target::Record { trace, reserved }) = (parent, target)
            {
                trace.submit(parent.span_id, SpanSet::LocalSpansInner(spans), reserved);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use rand::rng;
    use rand::seq::SliceRandom;
    use serial_test::serial;

    use super::*;
    use crate::collector::TestReporter;
    use crate::local::LocalSpan;
    use crate::util::tree::tree_str_from_span_records;

    #[test]
    fn noop_basic() {
        let span = Span::noop();
        let stack = Rc::new(RefCell::new(LocalSpanStack::with_capacity(16)));
        assert!(span.attach_into_stack(&stack).inner.is_none());
        assert!(stack.borrow_mut().enter_span("span1").is_none());
    }

    #[test]
    #[serial]
    fn root_collect() {
        let (reporter, spans) = TestReporter::new();
        crate::set_reporter(reporter, crate::collector::Config::default());
        {
            let _root = Span::root("root", SpanContext::new(TraceId(12), SpanId::default()));
        }
        crate::flush();
        let records = std::mem::take(&mut *spans.lock());
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].trace_id, TraceId(12));
        assert_eq!(records[0].parent_id, SpanId::default());
        assert_eq!(records[0].name, "root");
    }

    #[test]
    #[serial]
    fn root_cancel() {
        let (reporter, spans) = TestReporter::new();
        crate::set_reporter(reporter, crate::collector::Config::default());
        {
            let root = Span::root("root", SpanContext::random());
            root.cancel();
        }
        crate::flush();
        let records = std::mem::take(&mut *spans.lock());
        assert!(records.is_empty());
    }

    #[test]
    #[serial]
    fn span_with_parent() {
        let (reporter, spans) = TestReporter::new();
        crate::set_reporter(reporter, crate::collector::Config::default());
        {
            let parent_ctx = SpanContext::random();
            let root = Span::root("root", parent_ctx);
            let child1 =
                Span::enter_with_parent("child1", &root).with_properties(|| [("k1", "v1")]);
            let grandchild = Span::enter_with_parent("grandchild", &child1);
            let child2 = Span::enter_with_parent("child2", &root);

            crossbeam::scope(move |scope| {
                let mut rng = rng();
                let mut spans = [child1, grandchild, child2];
                spans.shuffle(&mut rng);
                for span in spans {
                    scope.spawn(|_| drop(span));
                }
            })
            .unwrap();
        }
        crate::flush();
        let records = std::mem::take(&mut *spans.lock());
        assert_eq!(
            tree_str_from_span_records(records),
            "\nroot []\n    child1 [(\"k1\", \"v1\")]\n        grandchild []\n    child2 []\n"
        );
    }

    #[test]
    #[serial]
    fn span_push_child_spans() {
        let (reporter, spans) = TestReporter::new();
        crate::set_reporter(reporter, crate::collector::Config::default());
        {
            let parent_ctx = SpanContext::random();
            let parent1 = Span::root("parent1", parent_ctx);
            let parent2 = Span::root("parent2", parent_ctx);
            let parent3 = Span::root("parent3", parent_ctx);
            let parent4 = Span::root("parent4", parent_ctx);
            let parent5 = Span::root("parent5", parent_ctx);

            let stack = Rc::new(RefCell::new(LocalSpanStack::with_capacity(16)));
            let collector = LocalCollector::new(None, Target::Local, stack.clone());
            {
                let _s = LocalSpan::enter_with_stack("child", stack);
            }
            let spans = collector.collect();

            for parent in [&parent1, &parent2, &parent3, &parent4, &parent5] {
                parent.push_child_spans(spans.clone());
            }

            crossbeam::scope(move |scope| {
                let mut rng = rng();
                let mut spans = [parent1, parent2, parent3, parent4, parent5];
                spans.shuffle(&mut rng);
                for span in spans {
                    scope.spawn(|_| drop(span));
                }
            })
            .unwrap();
        }
        crate::flush();
        let records = std::mem::take(&mut *spans.lock());
        assert_eq!(records.len(), 10);
        for i in 1..=5 {
            let name = format!("parent{i}");
            let parent = records.iter().find(|span| span.name == name).unwrap();
            assert_eq!(
                records
                    .iter()
                    .filter(|s| s.parent_id == parent.span_id && s.name == "child")
                    .count(),
                1
            );
        }
    }

    #[test]
    #[serial]
    fn span_communicate_via_stack() {
        let (reporter, spans) = TestReporter::new();
        crate::set_reporter(reporter, crate::collector::Config::default());
        {
            let stack = Rc::new(RefCell::new(LocalSpanStack::with_capacity(16)));

            {
                let parent_ctx = SpanContext::random();
                let root = Span::root("root", parent_ctx);
                let _g = root.attach_into_stack(&stack);
                let child = Span::enter_with_stack("child", &mut stack.borrow_mut());
                {
                    let _g = child.attach_into_stack(&stack);
                    let _s = Span::enter_with_stack("grandchild", &mut stack.borrow_mut());
                }
                let _s = LocalSpan::enter_with_stack("local", stack);
            }
        }
        crate::flush();
        let records = std::mem::take(&mut *spans.lock());
        assert_eq!(
            tree_str_from_span_records(records),
            "\nroot []\n    child []\n        grandchild []\n    local []\n"
        );
    }
}
