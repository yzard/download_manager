use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const WINDOW: Duration = Duration::from_secs(3);
const BUCKET: Duration = Duration::from_millis(50);

// One meter per transfer. Readers never consume samples, so multiple status
// clients see the same rate even while out-of-order ranges are waiting to write.
#[derive(Clone)]
pub struct ReceiveRate(Arc<Mutex<Window>>);

struct Window {
    start: Instant,
    buckets: VecDeque<(Instant, u64)>,
}

impl Window {
    fn expire(&mut self, now: Instant) {
        while self
            .buckets
            .front()
            .is_some_and(|(at, _)| now.duration_since(*at) >= WINDOW)
        {
            self.buckets.pop_front();
        }
    }

    fn record(&mut self, now: Instant, bytes: u64) {
        self.expire(now);
        if let Some((at, total)) = self.buckets.back_mut()
            && now.duration_since(*at) < BUCKET
        {
            *total += bytes;
        } else {
            self.buckets.push_back((now, bytes));
        }
    }

    fn speed(&mut self, now: Instant) -> u64 {
        self.expire(now);
        let seconds = now
            .duration_since(self.start)
            .clamp(Duration::from_secs(1), WINDOW)
            .as_secs_f64();
        (self.buckets.iter().map(|(_, bytes)| bytes).sum::<u64>() as f64 / seconds).round() as u64
    }
}

impl Default for ReceiveRate {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Window {
            start: Instant::now(),
            buckets: VecDeque::new(),
        })))
    }
}

impl ReceiveRate {
    pub fn record(&self, bytes: usize) {
        let mut window = self.0.lock().unwrap();
        window.record(Instant::now(), bytes as u64);
    }

    pub fn reset(&self) {
        let mut window = self.0.lock().unwrap();
        window.buckets.clear();
        window.start = Instant::now();
    }

    pub fn speed(&self) -> u64 {
        let mut window = self.0.lock().unwrap();
        window.speed(Instant::now())
    }
}

#[cfg(test)]
#[path = "../../../../tests/backend/src/worker/speed.rs"]
mod tests;
