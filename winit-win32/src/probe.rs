//! MEASUREMENT PROBE ONLY: timed spans for window creation.
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

pub(crate) static DEPTH: AtomicU32 = AtomicU32::new(0);

pub(crate) struct Span {
    name: &'static str,
    start: Instant,
}

impl Drop for Span {
    fn drop(&mut self) {
        tracing::info!(target: "winit_probe", "WPROBE {} {}us", self.name, self.start.elapsed().as_micros());
    }
}

pub(crate) fn span(name: &'static str) -> Span {
    Span { name, start: Instant::now() }
}

pub(crate) struct MsgSpan {
    msg: u32,
    depth: u32,
    start: Instant,
}

impl Drop for MsgSpan {
    fn drop(&mut self) {
        DEPTH.fetch_sub(1, Ordering::Relaxed);
        let us = self.start.elapsed().as_micros();
        if us >= 50 {
            tracing::info!(target: "winit_probe", "WPROBE msg=0x{:04x} depth={} {}us", self.msg, self.depth, us);
        }
    }
}

pub(crate) fn msg(msg: u32) -> MsgSpan {
    let depth = DEPTH.fetch_add(1, Ordering::Relaxed);
    MsgSpan { msg, depth, start: Instant::now() }
}
