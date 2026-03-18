use std::net::IpAddr;
use std::time::{Duration, Instant};

use dashmap::DashMap;

pub(crate) const CLEANUP_INTERVAL: Duration = Duration::from_secs(30);
pub(crate) const ENTRY_TTL: Duration = Duration::from_secs(60);

#[derive(Debug)]
pub struct RateLimiter {
    entries: DashMap<IpAddr, RateWindow>,
    limit: u32,
}

#[derive(Debug)]
struct RateWindow {
    count: u32,
    window_start: Instant,
}

impl RateLimiter {
    pub fn new(limit: u32) -> Self {
        Self {
            entries: DashMap::new(),
            limit,
        }
    }

    pub fn check(&self, ip: IpAddr) -> bool {
        if self.limit == 0 {
            return true;
        }
        let now = Instant::now();
        let mut entry = self.entries.entry(ip).or_insert_with(|| RateWindow {
            count: 0,
            window_start: now,
        });

        // Reset if the 1-second window expired.
        if now.duration_since(entry.window_start) >= Duration::from_secs(1) {
            entry.count = 1;
            entry.window_start = now;
            return true;
        }

        entry.count += 1;
        entry.count <= self.limit
    }

    pub fn cleanup(&self, max_age: Duration) {
        let now = Instant::now();
        self.entries
            .retain(|_, v| now.duration_since(v.window_start) < max_age);
    }

    pub fn tracked_ips(&self) -> usize {
        self.entries.len()
    }
}
