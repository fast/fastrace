// Copyright 2020 TiKV Project Authors. Licensed under Apache-2.0.

use std::borrow::Cow;
use std::sync::Arc;

use crate::Event;
use crate::collector::SpanContext;
use crate::collector::SpanId;
use crate::collector::trace::Trace;
use crate::local::span_queue::SpanHandle;
use crate::local::span_queue::SpanQueue;
use crate::util::RawSpans;

pub type CollectedSpans = (RawSpans, Option<SpanContext>, Target);

#[derive(Default)]
pub enum Target {
    #[default]
    Local,
    Context,
    Record {
        trace: Arc<Trace>,
        reserved: usize,
    },
}

pub struct SpanLine {
    target: Target,
    span_queue: SpanQueue,
    epoch: usize,
    parent: Option<SpanContext>,
}

impl SpanLine {
    pub fn new(
        capacity: usize,
        span_line_epoch: usize,
        parent: Option<SpanContext>,
        target: Target,
    ) -> Self {
        Self {
            span_queue: SpanQueue::with_capacity(capacity),
            target,
            epoch: span_line_epoch,
            parent,
        }
    }

    fn recording(&self) -> bool {
        !matches!(self.target, Target::Context)
    }

    pub fn for_children(&mut self) -> Option<Arc<Trace>> {
        let Target::Record { trace, reserved } = &mut self.target else {
            return None;
        };
        if self.span_queue.current_parent_id().is_some() {
            let end = self.span_queue.len();
            if *reserved < end {
                *reserved += trace.reserve_local(end - *reserved);
                if *reserved < end {
                    return None;
                }
            }
        }
        Some(trace.clone())
    }

    #[inline]
    pub fn span_line_epoch(&self) -> usize {
        self.epoch
    }

    #[inline]
    pub fn start_span(&mut self, name: impl Into<Cow<'static, str>>) -> Option<LocalSpanHandle> {
        let span_handle = if self.recording() {
            Handle::Recorded(self.span_queue.start_span(name)?)
        } else {
            let context = self.parent.as_mut()?;
            if !context.sampled {
                return None;
            }
            Handle::Context(std::mem::replace(&mut context.span_id, SpanId::next_id()))
        };
        Some(LocalSpanHandle {
            span_handle,
            span_line_epoch: self.epoch,
        })
    }

    #[inline]
    pub fn finish_span(&mut self, handle: LocalSpanHandle) {
        if self.epoch == handle.span_line_epoch {
            match handle.span_handle {
                Handle::Recorded(h) => self.span_queue.finish_span(h),
                Handle::Context(id) => self.parent.as_mut().unwrap().span_id = id,
            }
        }
    }

    #[inline]
    pub fn add_event(&mut self, event: Event) {
        if !self.recording() {
            return;
        }

        self.span_queue.add_event(event);
    }

    #[inline]
    pub fn add_properties<K, V, I, F>(&mut self, properties: F)
    where
        K: Into<Cow<'static, str>>,
        V: Into<Cow<'static, str>>,
        I: IntoIterator<Item = (K, V)>,
        F: FnOnce() -> I,
    {
        if !self.recording() {
            return;
        }

        self.span_queue.add_properties(properties());
    }

    #[inline]
    pub fn add_link(&mut self, link: SpanContext) {
        if !self.recording() {
            return;
        }

        self.span_queue.add_link(link);
    }

    #[inline]
    pub fn with_properties<K, V, I, F>(&mut self, handle: &LocalSpanHandle, properties: F)
    where
        K: Into<Cow<'static, str>>,
        V: Into<Cow<'static, str>>,
        I: IntoIterator<Item = (K, V)>,
        F: FnOnce() -> I,
    {
        if self.epoch == handle.span_line_epoch
            && let Handle::Recorded(h) = &handle.span_handle
        {
            self.span_queue.with_properties(h, properties());
        }
    }

    #[inline]
    pub fn with_link(&mut self, handle: &LocalSpanHandle, link: SpanContext) {
        if self.epoch == handle.span_line_epoch
            && let Handle::Recorded(h) = &handle.span_handle
        {
            self.span_queue.with_link(h, link);
        }
    }

    #[inline]
    pub fn current_parent(&self) -> Option<SpanContext> {
        let mut parent = self.parent?;
        if let Some(id) = self.span_queue.current_parent_id() {
            parent.span_id = id;
        }
        Some(parent)
    }

    #[inline]
    pub fn collect(self, span_line_epoch: usize) -> Option<CollectedSpans> {
        (self.epoch == span_line_epoch)
            .then(move || (self.span_queue.take_queue(), self.parent, self.target))
    }
}

pub struct LocalSpanHandle {
    pub span_line_epoch: usize,
    span_handle: Handle,
}

enum Handle {
    Recorded(SpanHandle),
    Context(SpanId),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collector::SpanId;
    use crate::prelude::TraceId;
    use crate::util::tree::tree_str_from_raw_spans;

    #[test]
    fn span_line_basic() {
        let mut span_line = SpanLine::new(16, 1, None, Target::Local);
        {
            let span1 = span_line.start_span("span1").unwrap();
            {
                let span2 = span_line.start_span("span2").unwrap();
                {
                    let span3 = span_line.start_span("span3").unwrap();
                    span_line.with_properties(&span3, || [("k1", "v1")]);
                    span_line.finish_span(span3);
                }
                span_line.finish_span(span2);
            }
            span_line.finish_span(span1);
        }
        let (spans, parent, _) = span_line.collect(1).unwrap();
        assert!(parent.is_none());
        assert_eq!(
            tree_str_from_raw_spans(spans),
            r#"
span1 []
    span2 []
        span3 [("k1", "v1")]
"#
        );
    }

    #[test]
    fn current_parent() {
        let context = SpanContext::new(TraceId(1234), SpanId::default());
        let mut span_line = SpanLine::new(16, 1, Some(context), Target::Local);

        let current = span_line.current_parent().unwrap();
        assert_eq!(current, context);

        let span = span_line.start_span("span").unwrap();
        let current = span_line.current_parent().unwrap();
        assert_eq!(
            current,
            SpanContext::new(
                TraceId(1234),
                span_line.span_queue.current_parent_id().unwrap()
            )
        );
        span_line.finish_span(span);

        let current = span_line.current_parent().unwrap();
        assert_eq!(current, context);

        let (spans, parent, _) = span_line.collect(1).unwrap();
        assert_eq!(parent.unwrap(), context);
        assert_eq!(
            tree_str_from_raw_spans(spans),
            r#"
span []
"#
        );
    }

    #[test]
    fn unmatched_epoch_add_properties() {
        let mut span_line1 = SpanLine::new(16, 1, None, Target::Local);
        let mut span_line2 = SpanLine::new(16, 2, None, Target::Local);
        assert_eq!(span_line1.span_line_epoch(), 1);
        assert_eq!(span_line2.span_line_epoch(), 2);

        let span = span_line1.start_span("span").unwrap();
        span_line2.with_properties(&span, || [("k1", "v1")]);
        span_line1.finish_span(span);

        let raw_spans = span_line1.collect(1).unwrap().0;
        assert_eq!(raw_spans.len(), 1);
        assert!(raw_spans[0].properties.is_empty());

        let raw_spans = span_line2.collect(2).unwrap().0;
        assert!(raw_spans.is_empty());
    }

    #[test]
    fn unmatched_epoch_finish_span() {
        let item = SpanContext::new(TraceId(1234), SpanId::default());
        let mut span_line1 = SpanLine::new(16, 1, Some(item), Target::Local);
        let mut span_line2 = SpanLine::new(16, 2, None, Target::Local);
        assert_eq!(span_line1.span_line_epoch(), 1);
        assert_eq!(span_line2.span_line_epoch(), 2);

        let span = span_line1.start_span("span").unwrap();
        let before = span_line1.current_parent().unwrap();
        span_line2.finish_span(span);

        let after = span_line1.current_parent().unwrap();
        assert_eq!(before, after);

        let (spans, parent, _) = span_line1.collect(1).unwrap();
        let parent = parent.unwrap();
        assert_eq!(parent, item);
        assert_eq!(spans.len(), 1);

        let (spans, parent, _) = span_line2.collect(2).unwrap();
        assert!(parent.is_none());
        assert!(spans.is_empty());
    }

    #[test]
    fn unmatched_epoch_collect() {
        let span_line1 = SpanLine::new(16, 1, None, Target::Local);
        let span_line2 = SpanLine::new(16, 2, None, Target::Local);
        assert_eq!(span_line1.span_line_epoch(), 1);
        assert_eq!(span_line2.span_line_epoch(), 2);
        assert!(span_line1.collect(2).is_none());
        assert!(span_line2.collect(1).is_none());
    }
}
