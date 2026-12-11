//! The server's upload limit (`max_egress_mbps`): a token bucket shared by everything the server
//! sends, and the rate meters behind refusing new viewers once watched streams would exceed it.
//!
//! Sends come in three priorities. Voice is always sent ([`EgressBudget::spend_always`]). Video
//! is sent while budget is left ([`EgressBudget::try_spend`]). File downloads take only what is
//! left over ([`EgressBudget::spend_spare`]).

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Bytes per second in one Mbps.
const BYTES_PER_MBPS: u64 = 125_000;

/// How long a file download waits for spare budget before it sends a chunk anyway, so downloads
/// still trickle while voice and video use the whole limit.
const MAX_SPARE_WAIT: Duration = Duration::from_millis(250);

/// Length of each of the two windows a [`RateMeter`] averages over. Two windows span at least
/// one GOP of a stream, so a keyframe does not swing the average.
const RATE_WINDOW: Duration = Duration::from_secs(2);

/// Server-wide upload budget: a token bucket that refills at the limit and holds one second of
/// it, so keyframes to several viewers fit. Unlimited budgets take no lock.
#[derive(Debug)]
pub struct EgressBudget {
    /// Refill rate and bucket size, in bytes per second (`0` = unlimited).
    bytes_per_sec: u64,
    bucket: Mutex<Bucket>,
}

#[derive(Debug)]
struct Bucket {
    /// Bytes that may be sent now. Negative after an overdraft, which later sends repay.
    tokens: i64,
    /// When `tokens` was last refilled, less any fraction of a byte not yet credited.
    refilled_at: Instant,
}

impl EgressBudget {
    /// A budget of `limit_mbps` megabits per second; `0` means unlimited.
    pub fn new(limit_mbps: u32) -> Self {
        Self::new_at(limit_mbps, Instant::now())
    }

    /// A budget that never holds anything back.
    pub fn unlimited() -> Self {
        Self::new(0)
    }

    fn new_at(limit_mbps: u32, now: Instant) -> Self {
        let bytes_per_sec = u64::from(limit_mbps) * BYTES_PER_MBPS;
        Self {
            bytes_per_sec,
            bucket: Mutex::new(Bucket {
                tokens: bytes_per_sec as i64,
                refilled_at: now,
            }),
        }
    }

    /// The limit in bytes per second, or `None` when unlimited.
    pub fn limit_bytes_per_sec(&self) -> Option<u64> {
        (self.bytes_per_sec > 0).then_some(self.bytes_per_sec)
    }

    /// Whether the budget limits anything.
    pub fn is_limited(&self) -> bool {
        self.bytes_per_sec > 0
    }

    /// Counts `bytes` that are sent whatever the budget, such as voice. They may overdraw the
    /// budget, which then holds back video and files until it recovers.
    pub fn spend_always(&self, bytes: usize) {
        self.spend_always_at(bytes, Instant::now());
    }

    fn spend_always_at(&self, bytes: usize, now: Instant) {
        if !self.is_limited() {
            return;
        }
        let mut bucket = self.refilled(now);
        self.take(&mut bucket, bytes);
    }

    /// Takes `bytes` of video if any budget is left and returns whether they may be sent. The
    /// last bytes left let a whole frame through, so a keyframe larger than what remains still
    /// goes out; later frames wait until that overdraft is repaid.
    pub fn try_spend(&self, bytes: usize) -> bool {
        self.try_spend_at(bytes, Instant::now())
    }

    fn try_spend_at(&self, bytes: usize, now: Instant) -> bool {
        if !self.is_limited() {
            return true;
        }
        let mut bucket = self.refilled(now);
        if bucket.tokens <= 0 {
            return false;
        }
        self.take(&mut bucket, bytes);
        true
    }

    /// Takes `bytes` for a file download once half the bucket would still be left afterwards,
    /// so downloads use only what voice and video leave over. Waits at most a quarter of a
    /// second, then takes them anyway, so downloads never stall completely.
    pub async fn spend_spare(&self, bytes: usize) {
        if !self.is_limited() {
            return;
        }
        let deadline = Instant::now() + MAX_SPARE_WAIT;
        loop {
            let now = Instant::now();
            let wait = match self.try_spend_spare_at(bytes, now) {
                Ok(()) => return,
                Err(wait) => wait,
            };
            let left = deadline.saturating_duration_since(now);
            if left.is_zero() {
                self.take(&mut self.refilled(now), bytes);
                return;
            }
            tokio::time::sleep(wait.min(left)).await;
        }
    }

    /// Takes `bytes` if half the bucket stays left, or returns how long until it would.
    fn try_spend_spare_at(&self, bytes: usize, now: Instant) -> Result<(), Duration> {
        if !self.is_limited() {
            return Ok(());
        }
        let reserve = self.capacity() / 2;
        let mut bucket = self.refilled(now);
        let short = (reserve.saturating_add(as_tokens(bytes))).saturating_sub(bucket.tokens);
        if short <= 0 {
            self.take(&mut bucket, bytes);
            return Ok(());
        }
        let wait_nanos = (short as u128 * 1_000_000_000).div_ceil(u128::from(self.bytes_per_sec));
        Err(Duration::from_nanos(wait_nanos as u64))
    }

    /// Bucket size: one second of the limit.
    fn capacity(&self) -> i64 {
        self.bytes_per_sec as i64
    }

    /// Removes `bytes` from the bucket. Debt stops at one bucket, so the budget recovers within
    /// two seconds whatever was sent.
    fn take(&self, bucket: &mut Bucket, bytes: usize) {
        bucket.tokens = bucket
            .tokens
            .saturating_sub(as_tokens(bytes))
            .max(-self.capacity());
    }

    /// Locks the bucket after crediting the bytes earned since its last refill.
    fn refilled(&self, now: Instant) -> MutexGuard<'_, Bucket> {
        let mut bucket = self.bucket.lock().unwrap_or_else(PoisonError::into_inner);
        let elapsed = now.saturating_duration_since(bucket.refilled_at);
        let earned = elapsed.as_nanos() * u128::from(self.bytes_per_sec) / 1_000_000_000;
        let capacity = self.capacity();
        if earned >= (capacity - bucket.tokens) as u128 {
            bucket.tokens = capacity;
            bucket.refilled_at = now;
        } else if earned > 0 {
            bucket.tokens += earned as i64;
            // Advance only by the time those whole bytes took, keeping the fraction for later.
            let credited = earned * 1_000_000_000 / u128::from(self.bytes_per_sec);
            bucket.refilled_at += Duration::from_nanos(credited as u64);
        }
        bucket
    }
}

fn as_tokens(bytes: usize) -> i64 {
    i64::try_from(bytes).unwrap_or(i64::MAX)
}

/// Average rate of bytes recorded over the last two to four seconds.
#[derive(Debug)]
pub(crate) struct RateMeter {
    windows: Mutex<RateWindows>,
}

#[derive(Debug)]
struct RateWindows {
    /// Start of the current window.
    started_at: Instant,
    /// Bytes recorded in the previous full window.
    previous: u64,
    /// Bytes recorded in the current window so far.
    current: u64,
}

impl RateMeter {
    pub(crate) fn new() -> Self {
        Self::new_at(Instant::now())
    }

    fn new_at(now: Instant) -> Self {
        Self {
            windows: Mutex::new(RateWindows {
                started_at: now,
                previous: 0,
                current: 0,
            }),
        }
    }

    pub(crate) fn record(&self, bytes: usize) {
        self.record_at(bytes, Instant::now());
    }

    fn record_at(&self, bytes: usize, now: Instant) {
        let mut windows = self.rolled(now);
        windows.current = windows.current.saturating_add(bytes as u64);
    }

    /// Bytes per second over the previous window and the current one. Reads low during the
    /// first window, which has no previous one.
    pub(crate) fn bytes_per_sec(&self) -> u64 {
        self.bytes_per_sec_at(Instant::now())
    }

    fn bytes_per_sec_at(&self, now: Instant) -> u64 {
        let windows = self.rolled(now);
        let span = RATE_WINDOW + now.saturating_duration_since(windows.started_at);
        let bytes = u128::from(windows.previous) + u128::from(windows.current);
        (bytes * 1_000_000_000 / span.as_nanos()) as u64
    }

    /// Locks the windows after moving on to the window `now` falls in.
    fn rolled(&self, now: Instant) -> MutexGuard<'_, RateWindows> {
        let mut windows = self.windows.lock().unwrap_or_else(PoisonError::into_inner);
        let elapsed = now.saturating_duration_since(windows.started_at);
        if elapsed >= 2 * RATE_WINDOW {
            windows.previous = 0;
            windows.current = 0;
            windows.started_at = now;
        } else if elapsed >= RATE_WINDOW {
            windows.previous = windows.current;
            windows.current = 0;
            windows.started_at += RATE_WINDOW;
        }
        windows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[tokio::test]
    async fn unlimited_budget_sends_everything() {
        let budget = EgressBudget::unlimited();
        assert_eq!(budget.limit_bytes_per_sec(), None);
        budget.spend_always(usize::MAX);
        assert!(budget.try_spend(usize::MAX));
        assert!(budget.try_spend(usize::MAX));
        budget.spend_spare(usize::MAX).await;
    }

    #[test]
    fn video_may_overdraw_once_then_waits_for_the_refill() {
        let t0 = Instant::now();
        // 8 Mbps: 1 MB per second, which is also the bucket size.
        let budget = EgressBudget::new_at(8, t0);
        assert_eq!(budget.limit_bytes_per_sec(), Some(1_000_000));

        assert!(budget.try_spend_at(900_000, t0));
        // 100 kB are left, and a 400 kB keyframe still goes out on them.
        assert!(budget.try_spend_at(400_000, t0));
        assert!(!budget.try_spend_at(1, t0), "the overdraft must be repaid");
        // 300 kB of debt takes 300 ms to repay.
        assert!(!budget.try_spend_at(1, t0 + 300 * MS));
        assert!(budget.try_spend_at(1, t0 + 301 * MS));
    }

    #[test]
    fn refill_stops_at_one_second_of_the_limit() {
        let t0 = Instant::now();
        let budget = EgressBudget::new_at(8, t0);
        let later = t0 + Duration::from_secs(10);
        assert!(budget.try_spend_at(1_000_001, later));
        assert!(
            !budget.try_spend_at(1, later),
            "ten idle seconds still buy only one"
        );
    }

    #[test]
    fn many_small_refills_add_up_to_the_rate() {
        let t0 = Instant::now();
        // 125 000 bytes per second: one byte every 8 µs.
        let budget = EgressBudget::new_at(1, t0);
        assert!(budget.try_spend_at(125_000, t0));
        // Check every 5 µs for a second; each check earns less than a byte.
        for step in 1..=200_000u32 {
            budget.spend_always_at(0, t0 + Duration::from_micros(5 * u64::from(step)));
        }
        let tokens = budget.bucket.lock().unwrap().tokens;
        assert!((124_999..=125_000).contains(&tokens), "{tokens}");
    }

    #[test]
    fn voice_always_goes_out_and_holds_back_video() {
        let t0 = Instant::now();
        let budget = EgressBudget::new_at(8, t0);
        budget.spend_always_at(1_500_000, t0);
        assert!(!budget.try_spend_at(1, t0));
        // Debt is capped at one bucket, so video recovers within a second.
        budget.spend_always_at(usize::MAX, t0);
        assert!(budget.try_spend_at(1, t0 + 1001 * MS));
    }

    #[test]
    fn files_use_only_what_leaves_half_the_bucket() {
        let t0 = Instant::now();
        let budget = EgressBudget::new_at(8, t0);
        assert!(budget.try_spend_spare_at(500_000, t0).is_ok());
        // Half the bucket is the reserve: the next 100 kB wait for 100 kB of refill.
        assert_eq!(
            budget.try_spend_spare_at(100_000, t0),
            Err(Duration::from_millis(100))
        );
        assert!(budget.try_spend_spare_at(100_000, t0 + 100 * MS).is_ok());
        // Video still has the reserve.
        assert!(budget.try_spend_at(500_000, t0 + 100 * MS));
    }

    #[tokio::test]
    async fn files_send_anyway_after_the_longest_wait() {
        let budget = EgressBudget::new(8);
        budget.spend_always(usize::MAX);
        let started = Instant::now();
        budget.spend_spare(64 * 1024).await;
        let waited = started.elapsed();
        assert!(waited >= MAX_SPARE_WAIT, "{waited:?}");
        assert!(waited < MAX_SPARE_WAIT * 4, "{waited:?}");
    }

    #[test]
    fn rate_meter_averages_the_last_two_windows() {
        let t0 = Instant::now();
        let meter = RateMeter::new_at(t0);
        // First window: 1 MB in 1 s reads over the 2 s window plus 1 s.
        meter.record_at(1_000_000, t0);
        assert_eq!(meter.bytes_per_sec_at(t0 + 1000 * MS), 333_333);
        // Second window: the first is now the previous one.
        meter.record_at(1_000_000, t0 + 2000 * MS);
        assert_eq!(meter.bytes_per_sec_at(t0 + 2000 * MS), 1_000_000);
        // Third window: the first window drops out.
        assert_eq!(meter.bytes_per_sec_at(t0 + 4000 * MS), 500_000);
        // After two quiet windows, nothing is left.
        assert_eq!(meter.bytes_per_sec_at(t0 + 8000 * MS), 0);
    }
}
