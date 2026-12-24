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

// This file is derived from [1] under the original license header:
// Copyright 2020 TiKV Project Authors. Licensed under Apache-2.0.
// [1]: https://github.com/tikv/minitrace-rust/blob/v0.6.4/minitrace/src/util/spsc.rs

use rtrb::Consumer;
use rtrb::Producer;
use rtrb::RingBuffer;

pub fn bounded<T>(capacity: usize) -> (Sender<T>, Receiver<T>) {
    let (tx, rx) = RingBuffer::new(capacity);
    (Sender { tx }, Receiver { rx })
}

pub struct Sender<T> {
    tx: Producer<T>,
}

pub struct Receiver<T> {
    rx: Consumer<T>,
}

#[derive(Debug)]
pub struct ChannelClosed;

impl<T> Sender<T> {
    #[inline]
    pub(crate) fn is_under_pressure(&self) -> bool {
        let capacity = self.tx.buffer().capacity();
        self.tx.slots() * 2 < capacity
    }

    /// Sends a value, discarding it if the ring is full.
    pub fn send(&mut self, value: T) {
        self.try_send(value);
    }

    pub(crate) fn try_send(&mut self, value: T) -> bool {
        self.tx.push(value).is_ok()
    }
}

impl<T> Receiver<T> {
    /// Drain one snapshot so a busy producer cannot keep extending this pass.
    pub(crate) fn drain(&mut self, f: &mut impl FnMut(T)) -> bool {
        // Check before taking the snapshot so we never miss a producer's final push.
        let connected = !self.rx.is_abandoned();
        let available = self.rx.slots();
        let chunk = self
            .rx
            .read_chunk(available)
            .expect("only this consumer can remove messages");
        chunk.into_iter().for_each(f);
        connected
    }

    pub fn try_recv(&mut self) -> Result<Option<T>, ChannelClosed> {
        if let Ok(val) = self.rx.pop() {
            Ok(Some(val))
        } else if self.rx.is_abandoned() {
            Err(ChannelClosed)
        } else {
            Ok(None)
        }
    }
}
