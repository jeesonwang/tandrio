use crate::CacheUsageSnapshot;

use super::breakdown::Breakdown;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Space {
    pub remaining: u64,
    pub free: u64,
    pub buffer: u64,
    pub at: u64,
    pub until: u64,
}

pub fn space(w: u64, p: u8, u: u64, d: u64) -> Space {
    let at = crate::session::compact::compact_at(w, p);
    let remaining = w.saturating_sub(u);
    Space {
        remaining,
        free: at.saturating_sub(u),
        buffer: (w - at).min(remaining),
        at,
        until: at.saturating_sub(d),
    }
}

pub fn allocate(weights: &[u64], seats: u8) -> Vec<u8> {
    let sum = weights
        .iter()
        .copied()
        .map(u128::from)
        .fold(0u128, u128::saturating_add);
    let mut out = vec![0; weights.len()];
    if sum == 0 || seats == 0 {
        return out;
    }

    let mut remainders = Vec::with_capacity(weights.len());
    for (index, weight) in weights.iter().copied().enumerate() {
        let scaled = u128::from(weight) * u128::from(seats);
        out[index] = (scaled / sum) as u8;
        remainders.push((std::cmp::Reverse(scaled % sum), index));
    }
    remainders.sort_unstable();
    let rest = seats.saturating_sub(out.iter().copied().sum());
    for (_, index) in remainders.into_iter().take(usize::from(rest)) {
        out[index] = out[index].saturating_add(1);
    }
    out
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContextReport {
    pub model: String,
    pub window: Option<u64>,
    pub used: Option<u64>,
    pub estimate: Option<u64>,
    pub conservative: Option<u64>,
    pub provider: bool,
    pub threshold: u8,
    pub space: Option<Space>,
    pub breakdown: Breakdown,
    pub cache_enabled: bool,
    pub cache: CacheUsageSnapshot,
    pub cache_counts_incomplete: bool,
}

impl ContextReport {
    pub fn available(&self) -> bool {
        self.window.is_some()
            || self.used.is_some()
            || self.estimate.is_some()
            || self.cache.last_input_tokens.is_some()
            || self.cache.last_cached_input_tokens.is_some()
            || self.cache.total_input_tokens > 0
            || self.cache.total_cached_input_tokens > 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_metrics_match_spec() {
        let g = space(64000, 80, 31250, 40000);
        assert_eq!(
            (g.remaining, g.free, g.buffer, g.at, g.until),
            (32750, 19950, 12800, 51200, 11200)
        );
        assert_eq!(allocate(&[31250, g.free, g.buffer], 100), [49, 31, 20]);
        assert_eq!(
            allocate(&[4000, 1250, 750, 250, 2000, 1000, 22000], 49),
            [6, 2, 1, 0, 3, 2, 35]
        );
        assert_eq!(space(64000, 80, 31250, 51200).until, 0);
        assert_eq!(space(101, 80, 101, 101).at, 81);
    }

    #[test]
    fn context_metrics_preserve_zero_weights_and_invariants() {
        assert_eq!(allocate(&[0, 0, 0], 100), [0, 0, 0]);
        assert_eq!(allocate(&[u64::MAX, 0], 100), [100, 0]);
        assert_eq!(allocate(&[0, 7, 0], 1), [0, 1, 0]);

        for w in [1u64, 101, 64000, u64::MAX] {
            for p in [1, 80, 100] {
                for u in [0, w / 2, w, w.saturating_add(1)] {
                    let g = space(w, p, u, u);
                    assert_eq!(g.free + g.buffer, g.remaining);
                    assert_eq!(
                        allocate(&[u.min(w), g.free, g.buffer], 100)
                            .iter()
                            .copied()
                            .sum::<u8>(),
                        100
                    );
                }
            }
        }
    }

    #[test]
    fn context_report_availability_tracks_known_values_and_cache_history() {
        let mut report = ContextReport::default();
        assert!(!report.available());
        report.cache.last_cached_input_tokens = Some(0);
        assert!(report.available());
        report.cache.last_cached_input_tokens = None;
        report.used = Some(0);
        assert!(report.available());
    }

    #[test]
    fn context_report_preserves_zero_missing_and_incomplete_cache_states() {
        let zero = chat::TokenLedger {
            reported_zero: true,
            ..Default::default()
        };
        let zero_cache = CacheUsageSnapshot::from(&zero);
        assert!(zero_cache.reported_zero);
        assert_eq!(zero_cache.last_input_tokens, None);

        let incomplete = chat::TokenLedger {
            last_input_tokens: Some(20),
            total_input_tokens: 20,
            cache_counts_incomplete: true,
            ..Default::default()
        };
        let incomplete_cache = CacheUsageSnapshot::from(&incomplete);
        assert!(incomplete_cache.cache_counts_incomplete);
        assert_eq!(incomplete_cache.last_cached_input_tokens, None);
        assert_eq!(incomplete_cache.total_cached_input_tokens, 0);

        let mut report = ContextReport {
            used: Some(0),
            cache: zero_cache,
            ..Default::default()
        };
        assert!(report.available());
        report.used = None;
        report.cache = CacheUsageSnapshot::default();
        report.cache_counts_incomplete = true;
        assert!(!report.available());
    }
}
