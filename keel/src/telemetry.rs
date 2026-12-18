//! Host-driven FIFO for `analytics.analytics_events.batch`. Enqueue only
//! consented EventInput objects with stable `event_id`s for server deduplication.
use crate::ports::TelemetryPort;
use serde_json::Value;
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

// Include the JSON envelope and a comma per event in the 1 MiB request budget.
const BUDGET: usize = (1 << 20) - b"{\"events\":[]}".len();
const MAX_EVENTS: usize = 500;

#[derive(Debug, PartialEq)]
pub enum Flush {
    Empty,
    Backoff(Duration),
    /// A successful RPC is terminal even for refused events (e.g. no consent).
    /// Inspect the per-event results rather than assuming all were stored.
    Completed(Value),
}

pub struct Telemetry<P> {
    port: P,
    queue: VecDeque<(Value, usize)>,
    capacity: usize,
    retry_at: Option<Instant>,
    delay: Duration,
}

impl<P: TelemetryPort> Telemetry<P> {
    pub fn new(port: P, capacity: usize) -> Self {
        Self {
            port,
            capacity,
            queue: VecDeque::new(),
            retry_at: None,
            delay: Duration::from_secs(1),
        }
    }

    /// Return the original event on overflow or if it cannot fit in one batch.
    pub fn enqueue(&mut self, event: Value) -> Result<(), Value> {
        if self.queue.len() >= self.capacity {
            return Err(event);
        }
        let size = event.to_string().len() + 1;
        if size > BUDGET {
            return Err(event);
        }
        self.queue.push_back((event, size));
        Ok(())
    }

    pub fn pending(&self) -> usize {
        self.queue.len()
    }

    /// Flush at most one batch per tick. Failure or cancellation retains the
    /// events. Poll with a monotonic clock; no executor or sleeping required.
    pub async fn flush(&mut self, now: Instant) -> Result<Flush, P::Error> {
        if self.queue.is_empty() {
            return Ok(Flush::Empty);
        }
        if let Some(wait) = self
            .retry_at
            .and_then(|t| t.checked_duration_since(now))
            .filter(|d| !d.is_zero())
        {
            return Ok(Flush::Backoff(wait));
        }
        let mut remaining = BUDGET;
        let mut batch = Vec::new();
        for (event, size) in self.queue.iter().take(MAX_EVENTS) {
            if *size > remaining {
                break;
            }
            remaining -= size;
            batch.push(event.clone());
        }
        match self.port.emit(&batch).await {
            Ok(response) => {
                self.queue.drain(..batch.len());
                self.retry_at = None;
                self.delay = Duration::from_secs(1);
                Ok(Flush::Completed(response))
            }
            Err(error) => {
                self.retry_at = Some(now + self.delay);
                self.delay = (self.delay * 2).min(Duration::from_secs(60));
                Err(error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Sink(Mutex<Vec<Vec<Value>>>);
    impl TelemetryPort for Sink {
        type Error = ();
        async fn emit(&self, events: &[Value]) -> Result<Value, ()> {
            let mut calls = self.0.lock().unwrap();
            calls.push(events.to_vec());
            if calls.len() == 3 {
                Ok(json!({"accepted_count":events.len()}))
            } else {
                Err(())
            }
        }
    }

    #[tokio::test]
    async fn bounded_fifo_retries_and_resets() {
        let mut t = Telemetry::new(Sink::default(), 501);
        let now = Instant::now();
        let tick = |s| now + Duration::from_secs(s);
        assert_eq!(t.flush(now).await, Ok(Flush::Empty));
        for i in 0..501 {
            t.enqueue(json!(i)).unwrap();
        }
        assert_eq!(t.enqueue(json!(501)), Err(json!(501)));
        assert!(t.flush(now).await.is_err());
        assert!(t.flush(tick(1)).await.is_err());
        assert_eq!(t.pending(), 501);
        assert_eq!(
            t.flush(tick(1)).await,
            Ok(Flush::Backoff(Duration::from_secs(2)))
        );
        assert_eq!(
            t.flush(tick(3)).await,
            Ok(Flush::Completed(json!({"accepted_count":500})))
        );
        assert_eq!(t.pending(), 1);
        assert!(t.flush(tick(3)).await.is_err());
        assert_eq!(
            t.flush(tick(3)).await,
            Ok(Flush::Backoff(Duration::from_secs(1)))
        );
        let calls = t.port.0.lock().unwrap();
        assert_eq!(calls[0], calls[2]);
        assert_eq!(calls[3], vec![json!(500)]);
    }

    #[tokio::test]
    async fn splits_by_encoded_bytes() {
        let mut t = Telemetry::new(Sink::default(), 2);
        assert!(t.enqueue(json!("x".repeat(BUDGET))).is_err());
        for _ in 0..2 {
            t.enqueue(json!("x".repeat(BUDGET / 2))).unwrap();
        }
        assert!(t.flush(Instant::now()).await.is_err());
        assert_eq!(t.port.0.lock().unwrap()[0].len(), 1);
    }
}
