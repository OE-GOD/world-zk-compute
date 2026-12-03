//! Job Queue Management
//!
//! Priority queue for execution requests with smart job selection.
//!
//! ## Features
//!
//! - Priority-based ordering (higher tip = higher priority)
//! - Deadline awareness (expiring jobs processed first)
//! - Duplicate detection
//! - Profitability filtering
//!
//! ## Job Selection Strategy
//!
//! Jobs are scored by:
//! 1. **Tip amount** - Higher tips = higher priority
//! 2. **Time urgency** - Jobs expiring soon get boosted
//! 3. **Program familiarity** - Cached programs preferred
//! 4. **Estimated complexity** - Simpler jobs first for throughput

use alloy::primitives::{Address, B256, U256};
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashSet};
use std::time::Instant;
use tracing::{debug, info};

/// A job in the queue
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct QueuedJob {
    /// Request ID
    pub request_id: u64,
    /// Program image ID
    pub image_id: B256,
    /// Input hash
    pub input_hash: B256,
    /// Input URL
    pub input_url: String,
    /// Input type (0 = Public, 1 = Private)
    pub input_type: u8,
    /// Tip amount (wei)
    pub tip: U256,
    /// Requester address
    pub requester: Address,
    /// Expiration timestamp (Unix seconds)
    pub expires_at: u64,
    /// When the job was added to queue
    pub queued_at: Instant,
    /// Estimated cycles (if known)
    pub estimated_cycles: Option<u64>,
    /// Whether program is cached
    pub program_cached: bool,
    /// Prefetched input data (if available)
    /// This is populated by the InputPrefetcher to reduce latency
    pub prefetched_input: Option<Vec<u8>>,
}

impl QueuedJob {
    /// Calculate job score for priority ordering
    pub fn score(&self) -> JobScore {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        // Time until expiration (0 if expired)
        let time_remaining = self.expires_at.saturating_sub(now);

        // Base score from tip (normalize to a reasonable range)
        let tip_score = (self.tip / U256::from(1_000_000_000_000_000u64)) // per 0.001 ETH
            .try_into()
            .unwrap_or(u64::MAX);

        // Urgency boost for jobs expiring soon (within 10 minutes)
        let urgency_boost = if time_remaining < 600 {
            100 - (time_remaining / 6) // 0-100 boost
        } else {
            0
        };

        // Cache bonus
        let cache_bonus = if self.program_cached { 50 } else { 0 };

        // Complexity penalty (prefer simpler jobs for throughput)
        let complexity_penalty = self
            .estimated_cycles
            .map(|c| c / 10_000_000) // penalty per 10M cycles
            .unwrap_or(0);

        JobScore {
            tip_score,
            urgency_boost,
            cache_bonus,
            complexity_penalty,
            expires_at: self.expires_at,
        }
    }
}

/// Composite score for job prioritization
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
pub struct JobScore {
    pub tip_score: u64,
    pub urgency_boost: u64,
    pub cache_bonus: u64,
    pub complexity_penalty: u64,
    pub expires_at: u64,
}

impl JobScore {
    pub fn total(&self) -> i64 {
        (self.tip_score + self.urgency_boost + self.cache_bonus) as i64
            - self.complexity_penalty as i64
    }
}

/// Wrapper for heap ordering
struct ScoredJob {
    job: QueuedJob,
    score: JobScore,
}

impl PartialEq for ScoredJob {
    fn eq(&self, other: &Self) -> bool {
        self.job.request_id == other.job.request_id
    }
}

impl Eq for ScoredJob {}

impl PartialOrd for ScoredJob {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ScoredJob {
    fn cmp(&self, other: &Self) -> Ordering {
        // Higher score = higher priority
        self.score.total().cmp(&other.score.total())
    }
}

/// Priority queue for jobs
pub struct JobQueue {
    /// Priority heap
    heap: BinaryHeap<ScoredJob>,
    /// Set of request IDs for deduplication
    seen: HashSet<u64>,
    /// Maximum queue size
    max_size: usize,
    /// Minimum tip threshold
    min_tip: U256,
}

impl JobQueue {
    /// Create a new job queue
    pub fn new(max_size: usize, min_tip: U256) -> Self {
        // max_size comes from the command line; do not allocate for all of it up front
        let initial_capacity = max_size.min(1024);
        Self {
            heap: BinaryHeap::with_capacity(initial_capacity),
            seen: HashSet::with_capacity(initial_capacity),
            max_size,
            min_tip,
        }
    }

    /// Add a job to the queue
    pub fn push(&mut self, job: QueuedJob) -> bool {
        // Check if already seen
        if self.seen.contains(&job.request_id) {
            debug!("Job {} already in queue", job.request_id);
            return false;
        }

        // Check tip threshold
        if job.tip < self.min_tip {
            debug!("Job {} below min tip threshold", job.request_id);
            return false;
        }

        // Check expiration
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        if job.expires_at <= now {
            debug!("Job {} already expired", job.request_id);
            return false;
        }

        // Check capacity
        if self.heap.len() >= self.max_size {
            // Only add if better than worst job. The heap keeps the best job
            // on top, so the worst one has to be searched for.
            let mut jobs = std::mem::take(&mut self.heap).into_vec();
            let worst = jobs
                .iter()
                .enumerate()
                .min_by_key(|(_, scored)| scored.score.total())
                .map(|(index, scored)| (index, scored.score.total()));
            let evicted = match worst {
                Some((index, worst_total)) if job.score().total() > worst_total => {
                    // Remove worst to make room
                    Some(jobs.swap_remove(index))
                }
                _ => None,
            };
            self.heap = BinaryHeap::from(jobs);

            match evicted {
                Some(removed) => {
                    self.seen.remove(&removed.job.request_id);
                }
                None => {
                    debug!("Job {} not better than worst in queue", job.request_id);
                    return false;
                }
            }
        }

        let score = job.score();
        let request_id = job.request_id;

        self.heap.push(ScoredJob { job, score });
        self.seen.insert(request_id);

        info!(
            "Added job {} to queue (score: {})",
            request_id,
            score.total()
        );
        true
    }

    /// Get the next best job
    pub fn pop(&mut self) -> Option<QueuedJob> {
        // Pop jobs until we find one that's still valid
        while let Some(scored) = self.heap.pop() {
            self.seen.remove(&scored.job.request_id);

            // Check if still valid (not expired)
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();

            if scored.job.expires_at > now {
                return Some(scored.job);
            }
            debug!("Skipping expired job {}", scored.job.request_id);
        }
        None
    }

    /// Iterate over jobs in the queue (for prefetching)
    pub fn iter_jobs(&self) -> impl Iterator<Item = &QueuedJob> {
        self.heap.iter().map(|scored| &scored.job)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_job(id: u64, tip_eth: f64, expires_in: u64) -> QueuedJob {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        QueuedJob {
            request_id: id,
            image_id: B256::ZERO,
            input_hash: B256::ZERO,
            input_url: "https://example.com".to_string(),
            input_type: 0,
            tip: U256::from((tip_eth * 1e18) as u128),
            requester: Address::ZERO,
            expires_at: now + expires_in,
            queued_at: Instant::now(),
            estimated_cycles: None,
            program_cached: false,
            prefetched_input: None,
        }
    }

    #[test]
    fn test_priority_ordering() {
        let mut queue = JobQueue::new(100, U256::ZERO);

        // Add jobs with different tips
        queue.push(make_job(1, 0.01, 3600)); // Low tip
        queue.push(make_job(2, 0.1, 3600)); // High tip
        queue.push(make_job(3, 0.05, 3600)); // Medium tip

        // Should get highest tip first
        assert_eq!(queue.pop().unwrap().request_id, 2);
        assert_eq!(queue.pop().unwrap().request_id, 3);
        assert_eq!(queue.pop().unwrap().request_id, 1);
    }

    #[test]
    fn test_urgency_boost() {
        let mut queue = JobQueue::new(100, U256::ZERO);

        // Job with lower tip but expiring soon
        queue.push(make_job(1, 0.01, 60)); // Expires in 1 minute
                                           // Job with higher tip but plenty of time
        queue.push(make_job(2, 0.02, 3600)); // Expires in 1 hour

        // Urgent job should come first despite lower tip
        let first = queue.pop().unwrap();
        assert_eq!(first.request_id, 1);
    }

    #[test]
    fn test_deduplication() {
        let mut queue = JobQueue::new(100, U256::ZERO);

        assert!(queue.push(make_job(1, 0.01, 3600)));
        assert!(!queue.push(make_job(1, 0.01, 3600))); // Duplicate

        // Only one job should be in the queue
        assert!(queue.pop().is_some());
        assert!(queue.pop().is_none());
    }

    #[test]
    fn test_min_tip_filter() {
        let min_tip = U256::from(10_000_000_000_000_000u64); // 0.01 ETH
        let mut queue = JobQueue::new(100, min_tip);

        assert!(!queue.push(make_job(1, 0.001, 3600))); // Below threshold
        assert!(queue.push(make_job(2, 0.02, 3600))); // Above threshold

        // Only one job should be in the queue
        assert!(queue.pop().is_some());
        assert!(queue.pop().is_none());
    }

    #[test]
    fn test_full_queue_evicts_worst_for_better_job() {
        let mut queue = JobQueue::new(2, U256::ZERO);
        assert!(queue.push(make_job(1, 0.01, 3600)));
        assert!(queue.push(make_job(2, 0.1, 3600)));

        // Better than the worst queued job (1) but not than the best (2)
        assert!(queue.push(make_job(3, 0.05, 3600)));

        // The worst job was evicted and may be queued again later
        assert!(!queue.seen.contains(&1));

        // Better than everything queued: the best job (2) stays, the worst (3) goes
        assert!(queue.push(make_job(4, 0.2, 3600)));
        assert!(!queue.seen.contains(&3));

        assert_eq!(queue.pop().unwrap().request_id, 4);
        assert_eq!(queue.pop().unwrap().request_id, 2);
        assert!(queue.pop().is_none());
    }

    #[test]
    fn test_full_queue_rejects_worse_job() {
        let mut queue = JobQueue::new(2, U256::ZERO);
        assert!(queue.push(make_job(1, 0.05, 3600)));
        assert!(queue.push(make_job(2, 0.1, 3600)));

        // Worse than everything queued, and a tie with the worst
        assert!(!queue.push(make_job(3, 0.01, 3600)));
        assert!(!queue.push(make_job(4, 0.05, 3600)));

        assert!(!queue.seen.contains(&3));
        assert_eq!(queue.pop().unwrap().request_id, 2);
        assert_eq!(queue.pop().unwrap().request_id, 1);
        assert!(queue.pop().is_none());
    }

    #[test]
    fn test_zero_capacity_queue_accepts_nothing() {
        let mut queue = JobQueue::new(0, U256::ZERO);
        assert!(!queue.push(make_job(1, 0.1, 3600)));
        assert!(queue.pop().is_none());
    }

    mod properties {
        use super::*;
        use proptest::prelude::*;

        /// A job whose score total is `score`: a tip of `score` × 0.001 ETH,
        /// far from expiry, no cache bonus or complexity penalty
        fn job_with_score(id: u64, score: u64) -> QueuedJob {
            let mut job = make_job(id, 0.0, 3600 * 24);
            job.tip = U256::from(score) * U256::from(1_000_000_000_000_000u64);
            job
        }

        proptest! {
            /// A full queue holds the best jobs it was offered: a newcomer
            /// replaces the lowest-scored queued job when it scores higher,
            /// and is refused otherwise. The queue never holds more than its
            /// capacity.
            #[test]
            fn prop_full_queue_keeps_the_best_jobs(
                capacity in 1usize..6,
                scores in prop::collection::vec(0u64..40, 1..30),
            ) {
                let mut queue = JobQueue::new(capacity, U256::ZERO);
                let mut model: Vec<i64> = Vec::new();

                for (id, score) in scores.iter().enumerate() {
                    let job = job_with_score(id as u64, *score);
                    prop_assert_eq!(job.score().total(), *score as i64);
                    let accepted = queue.push(job);

                    let score = *score as i64;
                    let expected = if model.len() < capacity {
                        model.push(score);
                        true
                    } else {
                        let (worst_index, worst) = model
                            .iter()
                            .copied()
                            .enumerate()
                            .min_by_key(|(_, s)| *s)
                            .unwrap();
                        if score > worst {
                            model[worst_index] = score;
                            true
                        } else {
                            false
                        }
                    };
                    prop_assert_eq!(accepted, expected, "push of score {}", score);

                    let mut held: Vec<i64> =
                        queue.iter_jobs().map(|j| j.score().total()).collect();
                    held.sort_unstable();
                    let mut want = model.clone();
                    want.sort_unstable();
                    prop_assert!(held.len() <= capacity);
                    prop_assert_eq!(held, want);
                }

                // Jobs come out best first
                let mut popped = Vec::new();
                while let Some(job) = queue.pop() {
                    popped.push(job.score().total());
                }
                let mut want = model.clone();
                want.sort_unstable_by(|a, b| b.cmp(a));
                prop_assert_eq!(popped, want);
            }
        }
    }
}
