// Copyright 2020 TiKV Project Authors. Licensed under Apache-2.0.

use std::borrow::Cow;
use std::cell::RefCell;
use std::rc::Rc;

use crate::Event;
use crate::collector::DEFAULT_CAPACITY;
use crate::collector::SpanContext;
use crate::local::local_span_line::CollectedSpans;
use crate::local::local_span_line::LocalSpanHandle;
use crate::local::local_span_line::SpanLine;
use crate::local::local_span_line::Target;

const DEFAULT_SPAN_STACK_SIZE: usize = 4096;

thread_local! {
    pub static LOCAL_SPAN_STACK: Rc<RefCell<LocalSpanStack>> = Rc::new(RefCell::new(LocalSpanStack::with_capacity(DEFAULT_SPAN_STACK_SIZE)));
}

pub struct LocalSpanStack {
    span_lines: Vec<SpanLine>,
    capacity: usize,
    next_span_line_epoch: usize,
}

impl LocalSpanStack {
    #[inline]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            span_lines: Vec::with_capacity(capacity / 8),
            capacity,
            next_span_line_epoch: 0,
        }
    }

    #[inline]
    pub fn enter_span(&mut self, name: impl Into<Cow<'static, str>>) -> Option<LocalSpanHandle> {
        let span_line = self.current_span_line()?;
        span_line.start_span(name)
    }

    #[inline]
    pub fn exit_span(&mut self, local_span_handle: LocalSpanHandle) {
        if let Some(span_line) = self.current_span_line() {
            debug_assert_eq!(
                span_line.span_line_epoch(),
                local_span_handle.span_line_epoch
            );
            span_line.finish_span(local_span_handle);
        }
    }

    #[inline]
    pub fn add_event(&mut self, event: Event) {
        if let Some(span_line) = self.current_span_line() {
            span_line.add_event(event);
        }
    }

    #[inline]
    pub fn add_link(&mut self, link: SpanContext) {
        if let Some(span_line) = self.current_span_line() {
            span_line.add_link(link);
        }
    }

    #[inline]
    pub fn register_span_line(
        &mut self,
        parent: Option<SpanContext>,
        target: Target,
    ) -> Option<SpanLineHandle> {
        if self.span_lines.len() >= self.capacity {
            return None;
        }

        let epoch = self.next_span_line_epoch;
        self.next_span_line_epoch = self.next_span_line_epoch.wrapping_add(1);

        let span_line = SpanLine::new(DEFAULT_CAPACITY, epoch, parent, target);
        self.span_lines.push(span_line);
        Some(SpanLineHandle {
            span_line_epoch: epoch,
        })
    }

    pub fn unregister_and_collect(
        &mut self,
        span_line_handle: SpanLineHandle,
    ) -> Option<CollectedSpans> {
        debug_assert_eq!(
            self.current_span_line().unwrap().span_line_epoch(),
            span_line_handle.span_line_epoch,
        );
        let span_line = self.span_lines.pop()?;
        span_line.collect(span_line_handle.span_line_epoch)
    }

    #[inline]
    pub fn add_properties<K, V, I, F>(&mut self, properties: F)
    where
        K: Into<Cow<'static, str>>,
        V: Into<Cow<'static, str>>,
        I: IntoIterator<Item = (K, V)>,
        F: FnOnce() -> I,
    {
        if let Some(span_line) = self.current_span_line() {
            span_line.add_properties(properties);
        }
    }

    #[inline]
    pub fn with_properties<K, V, I, F>(
        &mut self,
        local_span_handle: &LocalSpanHandle,
        properties: F,
    ) where
        K: Into<Cow<'static, str>>,
        V: Into<Cow<'static, str>>,
        I: IntoIterator<Item = (K, V)>,
        F: FnOnce() -> I,
    {
        debug_assert!(self.current_span_line().is_some());
        if let Some(span_line) = self.current_span_line() {
            debug_assert_eq!(
                span_line.span_line_epoch(),
                local_span_handle.span_line_epoch
            );
            span_line.with_properties(local_span_handle, properties);
        }
    }

    #[inline]
    pub fn with_link(&mut self, local_span_handle: &LocalSpanHandle, link: SpanContext) {
        debug_assert!(self.current_span_line().is_some());
        if let Some(span_line) = self.current_span_line() {
            debug_assert_eq!(
                span_line.span_line_epoch(),
                local_span_handle.span_line_epoch
            );
            span_line.with_link(local_span_handle, link);
        }
    }

    pub fn current_parent(&self) -> Option<SpanContext> {
        self.span_lines.last()?.current_parent()
    }

    #[inline]
    pub fn current_span_line(&mut self) -> Option<&mut SpanLine> {
        self.span_lines.last_mut()
    }
}

pub struct SpanLineHandle {
    span_line_epoch: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collector::SpanId;
    use crate::prelude::TraceId;
    use crate::util::tree::tree_str_from_raw_spans;

    #[test]
    fn span_stack_basic() {
        let mut span_stack = LocalSpanStack::with_capacity(16);

        let parent1 = SpanContext::new(TraceId(1234), SpanId::default());
        let span_line1 = span_stack
            .register_span_line(Some(parent1), Target::Local)
            .unwrap();
        {
            {
                let span1 = span_stack.enter_span("span1").unwrap();
                {
                    let span2 = span_stack.enter_span("span2").unwrap();
                    span_stack.exit_span(span2);
                }
                span_stack.exit_span(span1);
            }

            let parent2 = SpanContext::new(TraceId(1235), SpanId::default());
            let span_line2 = span_stack
                .register_span_line(Some(parent2), Target::Local)
                .unwrap();
            {
                let span3 = span_stack.enter_span("span3").unwrap();
                {
                    let span4 = span_stack.enter_span("span4").unwrap();
                    span_stack.exit_span(span4);
                }
                span_stack.exit_span(span3);
            }

            let (spans, parent, _) = span_stack.unregister_and_collect(span_line2).unwrap();
            assert_eq!(parent.unwrap(), parent2);
            assert_eq!(
                tree_str_from_raw_spans(spans),
                r"
span3 []
    span4 []
"
            );
        }

        let (spans, parent, _) = span_stack.unregister_and_collect(span_line1).unwrap();
        assert_eq!(parent.unwrap(), parent1);
        assert_eq!(
            tree_str_from_raw_spans(spans),
            r"
span1 []
    span2 []
"
        );
    }

    #[test]
    fn span_stack_is_full() {
        let mut span_stack = LocalSpanStack::with_capacity(4);

        let first = span_stack.register_span_line(None, Target::Local).unwrap();
        let second = span_stack.register_span_line(None, Target::Local).unwrap();
        let parent = SpanContext::new(TraceId(1234), SpanId::default());
        let third = span_stack
            .register_span_line(Some(parent), Target::Local)
            .unwrap();
        for id in [1235, 1236] {
            let fourth = span_stack.register_span_line(None, Target::Local).unwrap();
            let parent = SpanContext::new(TraceId(id), SpanId::default());
            assert!(
                span_stack
                    .register_span_line(Some(parent), Target::Local)
                    .is_none()
            );
            assert!(span_stack.register_span_line(None, Target::Local).is_none());
            span_stack.unregister_and_collect(fourth).unwrap();
        }
        span_stack.unregister_and_collect(third).unwrap();
        span_stack.unregister_and_collect(second).unwrap();
        span_stack.unregister_and_collect(first).unwrap();
    }

    #[test]
    fn current_parent() {
        let mut span_stack = LocalSpanStack::with_capacity(16);
        assert!(span_stack.current_parent().is_none());
        let parent1 = SpanContext::new(TraceId(1), SpanId(1));
        let span_line1 = span_stack
            .register_span_line(Some(parent1), Target::Local)
            .unwrap();
        assert_eq!(span_stack.current_parent().unwrap(), parent1);
        {
            let span_line2 = span_stack.register_span_line(None, Target::Local).unwrap();
            assert!(span_stack.current_parent().is_none());
            {
                let parent3 = SpanContext::new(TraceId(3), SpanId(3));
                let span_line3 = span_stack
                    .register_span_line(Some(parent3), Target::Local)
                    .unwrap();
                assert_eq!(span_stack.current_parent().unwrap(), parent3);
                let _ = span_stack.unregister_and_collect(span_line3).unwrap();
            }
            assert!(span_stack.current_parent().is_none());
            let _ = span_stack.unregister_and_collect(span_line2).unwrap();

            let parent4 = SpanContext::new(TraceId(4), SpanId(4));
            let span_line4 = span_stack
                .register_span_line(Some(parent4), Target::Local)
                .unwrap();
            assert_eq!(span_stack.current_parent().unwrap(), parent4);
            let _ = span_stack.unregister_and_collect(span_line4).unwrap();
        }
        assert_eq!(span_stack.current_parent().unwrap(), parent1);
        let _ = span_stack.unregister_and_collect(span_line1).unwrap();
        assert!(span_stack.current_parent().is_none());
    }

    #[test]
    #[should_panic]
    fn unmatched_span_line_exit_span() {
        let mut span_stack = LocalSpanStack::with_capacity(16);
        let span_line1 = span_stack.register_span_line(None, Target::Local).unwrap();
        let span1 = span_stack.enter_span("span1").unwrap();
        {
            let span_line2 = span_stack
                .register_span_line(
                    Some(SpanContext::new(TraceId(1234), SpanId::default())),
                    Target::Local,
                )
                .unwrap();
            span_stack.exit_span(span1);
            let _ = span_stack.unregister_and_collect(span_line2).unwrap();
        }
        let _ = span_stack.unregister_and_collect(span_line1).unwrap();
    }

    #[test]
    #[should_panic]
    fn unmatched_span_line_add_properties() {
        let mut span_stack = LocalSpanStack::with_capacity(16);
        let span_line1 = span_stack.register_span_line(None, Target::Local).unwrap();
        let span1 = span_stack.enter_span("span1").unwrap();
        {
            let span_line2 = span_stack
                .register_span_line(
                    Some(SpanContext::new(TraceId(1234), SpanId::default())),
                    Target::Local,
                )
                .unwrap();
            span_stack.with_properties(&span1, || [("k1", "v1")]);
            let _ = span_stack.unregister_and_collect(span_line2).unwrap();
        }
        span_stack.exit_span(span1);
        let _ = span_stack.unregister_and_collect(span_line1).unwrap();
    }

    #[test]
    #[should_panic]
    fn unmatched_span_line_collect() {
        let mut span_stack = LocalSpanStack::with_capacity(16);
        let span_line1 = span_stack.register_span_line(None, Target::Local).unwrap();
        {
            let span_line2 = span_stack
                .register_span_line(
                    Some(SpanContext::new(TraceId(1234), SpanId::default())),
                    Target::Local,
                )
                .unwrap();
            let _ = span_stack.unregister_and_collect(span_line1).unwrap();
            let _ = span_stack.unregister_and_collect(span_line2).unwrap();
        }
    }
}
