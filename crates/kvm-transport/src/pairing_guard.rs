//! 配对限流护栏：挂起上限、单源上限与连续失败冷却。

use std::collections::HashMap;
use std::net::IpAddr;
use std::time::Instant;

use crate::TransportError;
use crate::pairing::PairingConfig;

/// 配对限流护栏：挂起上限、单源上限、连续失败冷却。
pub struct PairingGuard {
    config: PairingConfig,
    next_session_id: u64,
    pending: HashMap<u64, IpAddr>,
    pending_per_ip: HashMap<IpAddr, usize>,
    failures: HashMap<IpAddr, u32>,
    cooldown_until: HashMap<IpAddr, Instant>,
}

impl PairingGuard {
    pub fn new(config: &PairingConfig) -> Self {
        Self {
            config: config.clone(),
            next_session_id: 1,
            pending: HashMap::new(),
            pending_per_ip: HashMap::new(),
            failures: HashMap::new(),
            cooldown_until: HashMap::new(),
        }
    }

    pub fn try_begin(&mut self, source: IpAddr) -> Result<u64, TransportError> {
        self.try_begin_at(source, Instant::now())
    }

    pub fn try_begin_at(&mut self, source: IpAddr, now: Instant) -> Result<u64, TransportError> {
        if let Some(until) = self.cooldown_until.get(&source).copied() {
            if now < until {
                return Err(TransportError::PairingCooldown);
            }
            self.cooldown_until.remove(&source);
            self.failures.remove(&source);
        }
        if self.pending.len() >= self.config.max_pending_sessions {
            return Err(TransportError::TooManyPendingPairings);
        }
        let per_ip = self.pending_per_ip.get(&source).copied().unwrap_or(0);
        if per_ip >= self.config.max_pending_per_ip {
            return Err(TransportError::TooManyPendingPairings);
        }
        let id = self.next_session_id;
        self.next_session_id = self.next_session_id.wrapping_add(1).max(1);
        self.pending.insert(id, source);
        *self.pending_per_ip.entry(source).or_insert(0) += 1;
        Ok(id)
    }

    pub fn finish(&mut self, session_id: u64, success: bool) {
        self.finish_at(session_id, success, Instant::now());
    }

    pub fn finish_at(&mut self, session_id: u64, success: bool, now: Instant) {
        let Some(source) = self.pending.remove(&session_id) else {
            return;
        };
        let remove_ip = match self.pending_per_ip.get_mut(&source) {
            Some(count) => {
                *count = count.saturating_sub(1);
                *count == 0
            }
            None => false,
        };
        if remove_ip {
            self.pending_per_ip.remove(&source);
        }
        if success {
            self.failures.remove(&source);
            self.cooldown_until.remove(&source);
        } else {
            let failures = self.failures.entry(source).or_insert(0);
            *failures += 1;
            if *failures >= self.config.max_failures {
                self.cooldown_until.insert(source, now + self.config.cooldown);
                self.failures.remove(&source);
            }
        }
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    pub fn pending_for_ip(&self, source: IpAddr) -> usize {
        self.pending_per_ip.get(&source).copied().unwrap_or(0)
    }

    pub fn failures_for_ip(&self, source: IpAddr) -> u32 {
        self.failures.get(&source).copied().unwrap_or(0)
    }

    pub fn is_in_cooldown_at(&self, source: IpAddr, now: Instant) -> bool {
        self.cooldown_until.get(&source).map(|until| now < *until).unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pairing::PairingConfig;
    use std::time::Duration;

    #[test]
    fn guard_enforces_concurrency_and_three_failure_cooldown() {
        let config = PairingConfig::default();
        let mut guard = PairingGuard::new(&config);
        let t0 = Instant::now();
        let ip1: IpAddr = "192.168.1.10".parse().unwrap();
        let ip2: IpAddr = "192.168.1.11".parse().unwrap();

        let s1 = guard.try_begin_at(ip1, t0).unwrap();
        assert!(matches!(guard.try_begin_at(ip1, t0), Err(TransportError::TooManyPendingPairings)));
        let s2 = guard.try_begin_at(ip2, t0).unwrap();
        let s3 = guard.try_begin_at("192.168.1.12".parse().unwrap(), t0).unwrap();
        let s4 = guard.try_begin_at("192.168.1.13".parse().unwrap(), t0).unwrap();
        assert!(matches!(
            guard.try_begin_at("192.168.1.14".parse().unwrap(), t0),
            Err(TransportError::TooManyPendingPairings)
        ));
        assert_eq!(guard.pending_count(), 4);
        guard.finish_at(s1, false, t0);
        guard.finish_at(s2, true, t0);
        guard.finish_at(s3, true, t0);
        guard.finish_at(s4, true, t0);
        assert_eq!(guard.pending_count(), 0);

        // ip1 已有一次失败，再连续失败两次后进入 60 秒冷却。
        let second = guard.try_begin_at(ip1, t0).unwrap();
        guard.finish_at(second, false, t0);
        let third = guard.try_begin_at(ip1, t0).unwrap();
        guard.finish_at(third, false, t0);
        assert!(guard.is_in_cooldown_at(ip1, t0 + Duration::from_secs(59)));
        assert!(matches!(guard.try_begin_at(ip1, t0 + Duration::from_secs(59)), Err(TransportError::PairingCooldown)));
        assert!(guard.try_begin_at(ip1, t0 + Duration::from_secs(60)).is_ok());
    }
}
