//! The summary has no advertised length. Count only its decoded text, then
//! confirm each part after validation. Saving the summary owns the final 1%.
use super::CompactOutput;
use crate::compaction::PROGRESS_SAVING;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::{
    sync::mpsc,
    time::{self, Duration, Instant, MissedTickBehavior},
};

// Keep hundredths of a percentage point between parts.
const TOP: u64 = PROGRESS_SAVING as u64 * 100;
const HALF_WAIT_MS: u64 = 60_000;
const HALF_SUMMARY_BYTES: u64 = 1024;

pub(super) struct Progress<'a> {
    tx: &'a mpsc::Sender<CompactOutput>,
    total: usize,
    completed: usize,
    floor: u64,
    waited_ms: u64,
    sent: Option<(u8, usize)>,
}

impl<'a> Progress<'a> {
    pub(super) fn new(tx: &'a mpsc::Sender<CompactOutput>, total: usize) -> Self {
        let mut progress = Self {
            tx,
            total,
            completed: 0,
            floor: 0,
            waited_ms: 0,
            sent: None,
        };
        progress.emit(0);
        progress
    }

    pub(super) async fn follow<T>(
        &mut self,
        request: impl Future<Output = T>,
        received: &AtomicUsize,
    ) -> T {
        let mut last = Instant::now();
        let mut ticks = time::interval(Duration::from_millis(100));
        ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
        tokio::pin!(request);
        loop {
            tokio::select! {
                biased;
                result = &mut request => return result,
                _ = ticks.tick() => {
                    let now = Instant::now();
                    self.observe(now - last, received.load(Ordering::Relaxed));
                    last = now;
                }
            }
        }
    }

    fn bounds(&self) -> (u64, u64) {
        // FX's wait curve earns at most half the remaining room. Freeze it
        // on the first text, then divide the rest among the unfinished parts.
        let start = self.floor
            + (TOP - self.floor) * self.waited_ms / (2 * (self.waited_ms + HALF_WAIT_MS));
        let end = start + (TOP - start) / (self.total - self.completed) as u64;
        (start, end)
    }

    fn observe(&mut self, elapsed: Duration, received: usize) {
        if received == 0 && elapsed <= Duration::from_secs(60) {
            self.waited_ms = (self.waited_ms + elapsed.as_millis() as u64).min(86_400_000);
        }
        let (start, end) = self.bounds();
        let bytes = received as u64;
        let span = end - start;
        let earned = if bytes == 0 {
            0
        } else {
            // Make the first text visible, leaving the boundary for validation.
            let first = 100.min(span.saturating_sub(1));
            first + (span - first) * bytes / (bytes + HALF_SUMMARY_BYTES)
        };
        self.emit(start + earned);
    }

    pub(super) fn complete_part(&mut self) {
        self.floor = self.bounds().1;
        self.completed += 1;
        self.waited_ms = 0;
        self.emit(self.floor);
    }

    fn emit(&mut self, value: u64) {
        let percent = (value / 100) as u8;
        let next = (percent, self.completed);
        // A slow viewer must never hold up the HTTP response. The only other
        // event is Finished, which always has a slot even if we skip a sample.
        if self.sent == Some(next) || self.tx.capacity() <= 1 {
            return;
        }
        let event = CompactOutput::Progress {
            percent,
            completed: self.completed,
            total: self.total,
        };
        if self.tx.try_send(event).is_ok() {
            self.sent = Some(next);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waiting_is_bounded_and_stops_at_first_summary_text() {
        let (tx, _rx) = mpsc::channel(16);
        let mut progress = Progress::new(&tx, 1);
        let ten_seconds = Duration::from_secs(10);
        progress.observe(ten_seconds, 0);
        assert_eq!(progress.sent, Some((7, 0)));
        progress.observe(Duration::from_secs(600), 0);
        assert_eq!(progress.sent, Some((7, 0)));
        progress.observe(ten_seconds, 1);
        assert_eq!(progress.sent, Some((8, 0)));
        progress.observe(ten_seconds, 1);
        assert_eq!(progress.sent, Some((8, 0)));
        progress.observe(ten_seconds, 1024);
        assert_eq!(progress.sent, Some((53, 0)));
        progress.observe(ten_seconds, 64 * 1024);
        assert!(matches!(progress.sent, Some((54..=98, 0))));
        progress.complete_part();
        assert_eq!(progress.sent, Some((99, 1)));
    }

    #[test]
    fn wait_never_earns_half_even_on_a_long_request() {
        let (tx, _rx) = mpsc::channel(100);
        let mut progress = Progress::new(&tx, 1);
        for _ in 0..2000 {
            progress.observe(Duration::from_secs(60), 0);
        }
        assert_eq!(progress.sent, Some((49, 0)));
    }

    #[test]
    fn each_request_starts_at_the_previous_floor() {
        let (tx, mut rx) = mpsc::channel(64);
        let mut progress = Progress::new(&tx, 3);
        for _ in 0..3 {
            progress.observe(Duration::from_secs(10), 0);
            progress.observe(Duration::ZERO, 2048);
            progress.complete_part();
        }
        let mut previous = None;
        while let Ok(CompactOutput::Progress {
            percent,
            completed,
            total,
        }) = rx.try_recv()
        {
            assert_eq!(total, 3);
            assert!(previous.is_none_or(|last| last < (percent, completed)));
            previous = Some((percent, completed));
        }
        assert_eq!(previous, Some((99, 3)));
    }

    #[tokio::test]
    async fn a_stalled_receiver_never_delays_the_request_or_its_result() {
        let (tx, _rx) = mpsc::channel(2);
        let mut progress = Progress::new(&tx, 1);
        let received = AtomicUsize::new(0);
        let result = progress.follow(async { 42 }, &received).await;
        assert_eq!(result, 42);
        progress.complete_part();
        assert!(
            tx.try_send(CompactOutput::Finished(Ok(String::new())))
                .is_ok()
        );
    }
}
