//! A wire tap that records what it sees, for the pins.

use loopctl::provider::wire::{
    WireChunk, WireExchange, WireExchangeId, WireRequestHead, WireResponseHead, WireTap,
};
use std::sync::Mutex;

/// One request as the tap saw it: exchange, method, url, body.
pub(crate) type SeenRequest = (u64, String, String, Vec<u8>);

/// One frame as the tap saw it: exchange, event, data.
pub(crate) type SeenChunk = (u64, String, Vec<u8>);

/// A tap that keeps every callback's figures.
#[derive(Default)]
pub(crate) struct RecordingTap {
    /// The requests: exchange, method, url, body.
    pub requests: Mutex<Vec<SeenRequest>>,
    /// The responses: exchange, status.
    pub responses: Mutex<Vec<(u64, u16)>>,
    /// The frames: exchange, event, data.
    pub chunks: Mutex<Vec<SeenChunk>>,
    /// The exchanges that ended.
    pub ends: Mutex<Vec<u64>>,
}

impl WireTap for RecordingTap {
    fn on_request(&self, exchange: WireExchangeId, head: WireRequestHead<'_>) {
        self.requests.lock().expect("the log").push((
            exchange.0,
            head.method.to_owned(),
            head.url.into_owned(),
            head.body.to_vec(),
        ));
    }

    fn on_response(&self, exchange: WireExchangeId, head: WireResponseHead<'_>) {
        self.responses
            .lock()
            .expect("the log")
            .push((exchange.0, head.status));
    }

    fn on_chunk(&self, exchange: WireExchangeId, chunk: WireChunk<'_>) {
        self.chunks.lock().expect("the log").push((
            exchange.0,
            chunk.event.to_owned(),
            chunk.data.to_vec(),
        ));
    }

    fn on_exchange_end(&self, exchange: WireExchangeId, _summary: WireExchange) {
        self.ends.lock().expect("the log").push(exchange.0);
    }
}
