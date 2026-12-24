//! Upload speed for auto-setup: timed uploads of zero bytes to Cloudflare's public speed test,
//! the endpoint its open-source speed test uses (ADR 0011). Nothing but the bytes is sent.

use std::time::{Duration, Instant};

const URL: &str = "https://speed.cloudflare.com/__up";
/// Upload sizes in order: small first, so a slow line stops before the big ones.
const SIZES: [usize; 7] = [
    100_000, 1_000_000, 1_000_000, 4_000_000, 4_000_000, 8_000_000, 8_000_000,
];
/// The whole test stays around this long.
const BUDGET: Duration = Duration::from_secs(10);

/// The upload speed in kbit/s, or `None` when the speed test could not be reached.
pub async fn measure() -> Option<u32> {
    let http = reqwest::Client::builder().timeout(BUDGET).build().ok()?;
    let started = Instant::now();
    let mut samples = Vec::new();
    for (index, size) in SIZES.into_iter().enumerate() {
        let left = BUDGET.saturating_sub(started.elapsed());
        if samples
            .last()
            .is_some_and(|&kbps| duration(size, kbps) > left)
        {
            break;
        }
        let sent = Instant::now();
        let answered = http.post(URL).body(vec![0u8; size]).send().await;
        if !answered.is_ok_and(|response| response.status().is_success()) {
            break;
        }
        // The first upload opens the connection (DNS, TLS), so its time is not upload speed.
        if index > 0 {
            samples.push(kbps(size, sent.elapsed()));
        }
    }
    estimate(samples)
}

fn kbps(bytes: usize, took: Duration) -> u32 {
    let bits = bytes as f64 * 8.0;
    (bits / took.as_secs_f64().max(0.001) / 1000.0).min(u32::MAX as f64) as u32
}

fn duration(bytes: usize, kbps: u32) -> Duration {
    Duration::from_secs_f64(bytes as f64 * 8.0 / (f64::from(kbps.max(1)) * 1000.0))
}

/// The 90th percentile, as Cloudflare's test reports: each sample also carries a round trip,
/// so the faster samples are closer to the line's speed.
fn estimate(mut samples: Vec<u32>) -> Option<u32> {
    samples.sort_unstable();
    samples
        .get((samples.len().checked_sub(1)?) * 9 / 10)
        .copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speed_is_bits_over_time() {
        assert_eq!(kbps(1_000_000, Duration::from_secs(1)), 8_000);
        assert_eq!(duration(1_000_000, 8_000), Duration::from_secs(1));
    }

    #[test]
    fn the_estimate_is_the_90th_percentile_and_none_without_samples() {
        assert_eq!(estimate(vec![]), None);
        assert_eq!(estimate(vec![5_000]), Some(5_000));
        assert_eq!(
            estimate(vec![9_000, 1_000, 8_000, 7_000, 6_000]),
            Some(8_000)
        );
    }
}
