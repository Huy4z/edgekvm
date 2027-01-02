//! Windows 注入纯逻辑：亚像素余数累加、键盘软连发状态机与 UIPI 零返回保护。

use std::time::Duration;

/// Windows 针对提权（High Integrity）窗口的 UIPI 权限边界提示。
pub const UIPI_PERMISSION_HINT: &str = "Windows UIPI blocks SendInput while an elevated (UAC/administrator) window has focus; run EdgeKVM as administrator to control elevated windows, and note that the UAC Secure Desktop and Win+L lock screen remain unreachable";

/// 亚像素鼠标位移余数累加器：避免分数缩放/浮点增量被逐次截断为 0。
#[derive(Debug, Clone, Default)]
pub struct MotionAccumulator {
    remainder_x: f64,
    remainder_y: f64,
}

impl MotionAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn remainder(&self) -> (f64, f64) {
        (self.remainder_x, self.remainder_y)
    }

    pub fn reset(&mut self) {
        self.remainder_x = 0.0;
        self.remainder_y = 0.0;
    }
}

/// 软件键盘连发参数：初始延迟后按固定间隔重复当前活动按键。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepeatConfig {
    pub initial_delay: Duration,
    pub interval: Duration,
}

impl Default for RepeatConfig {
    fn default() -> Self {
        Self { initial_delay: Duration::from_millis(500), interval: Duration::from_millis(32) }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ActiveRepeat {
    code: u16,
    next_due: Duration,
}

#[derive(Debug, Clone)]
pub struct KeyRepeatState {
    config: RepeatConfig,
    active: Option<ActiveRepeat>,
}

/// 单次 `SendInput` 调用的零返回保护策略（最多尝试次数，含首次）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SendInputPolicy {
    pub max_attempts: u32,
}

impl Default for SendInputPolicy {
    fn default() -> Self {
        Self { max_attempts: 2 }
    }
}

/// 有界调用 `SendInput` 后的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendInputOutcome {
    Delivered { attempts: u32 },
    BlockedByUipi { attempts: u32, notice: &'static str },
}

/// 记录连续零返回并保证绝不死循环的 `SendInput` 守卫。
#[derive(Debug, Clone)]
pub struct SendInputGuard {
    policy: SendInputPolicy,
    consecutive_zero_returns: u32,
    warning_active: bool,
}

impl MotionAccumulator {
    fn accumulate(remainder: &mut f64, delta: f64) -> i32 {
        if !delta.is_finite() {
            return 0;
        }
        let total = *remainder + delta;
        let rounded = total.round();
        if (total - rounded).abs() < 1e-9 {
            *remainder = 0.0;
            rounded as i32
        } else {
            let whole = total.trunc();
            *remainder = total - whole;
            whole as i32
        }
    }

    pub fn push(&mut self, dx: f64, dy: f64) -> (i32, i32) {
        (Self::accumulate(&mut self.remainder_x, dx), Self::accumulate(&mut self.remainder_y, dy))
    }
}

impl KeyRepeatState {
    pub fn new(config: RepeatConfig) -> Self {
        Self { config, active: None }
    }

    pub fn on_key_down(&mut self, code: u16, now: Duration) {
        self.active = Some(ActiveRepeat { code, next_due: now + self.config.initial_delay });
    }

    pub fn on_key_up(&mut self, code: u16) {
        if self.active.as_ref().is_some_and(|active| active.code == code) {
            self.active = None;
        }
    }

    pub fn on_tick(&mut self, now: Duration) -> Option<u16> {
        let active = self.active.as_mut()?;
        if now < active.next_due {
            return None;
        }
        let code = active.code;
        active.next_due = now + self.config.interval.max(Duration::from_millis(1));
        Some(code)
    }

    pub fn next_deadline(&self) -> Option<Duration> {
        self.active.as_ref().map(|active| active.next_due)
    }

    pub fn cancel(&mut self) {
        self.active = None;
    }

    pub fn release_all(&mut self) {
        self.cancel();
    }

    pub fn disconnect(&mut self) {
        self.cancel();
    }

    pub fn active_code(&self) -> Option<u16> {
        self.active.as_ref().map(|active| active.code)
    }
}

impl SendInputGuard {
    pub fn new(policy: SendInputPolicy) -> Self {
        Self { policy, consecutive_zero_returns: 0, warning_active: false }
    }

    pub fn send(&mut self, mut send_once: impl FnMut() -> u32, expected_count: u32) -> SendInputOutcome {
        let expected = expected_count.max(1);
        let max_attempts = self.policy.max_attempts.max(1);
        let mut attempts = 0;
        while attempts < max_attempts {
            attempts += 1;
            if send_once() >= expected {
                self.consecutive_zero_returns = 0;
                self.warning_active = false;
                return SendInputOutcome::Delivered { attempts };
            }
        }
        self.consecutive_zero_returns = self.consecutive_zero_returns.saturating_add(1);
        self.warning_active = true;
        SendInputOutcome::BlockedByUipi { attempts, notice: UIPI_PERMISSION_HINT }
    }

    pub fn consecutive_zero_returns(&self) -> u32 {
        self.consecutive_zero_returns
    }

    pub fn warning_active(&self) -> bool {
        self.warning_active
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    #[test]
    fn fractional_motion_accumulates_without_truncation_or_drift() {
        let mut acc = MotionAccumulator::new();
        let mut total = (0, 0);
        for _ in 0..5 {
            let (dx, dy) = acc.push(0.4, -0.4);
            total.0 += dx;
            total.1 += dy;
        }
        assert_eq!(total, (2, -2));
        assert!(acc.remainder().0.abs() < 1e-9);
        assert!(acc.remainder().1.abs() < 1e-9);

        let mut thirds = MotionAccumulator::new();
        let mut sum = (0, 0);
        for _ in 0..10 {
            let (dx, dy) = thirds.push(0.3, 0.3);
            sum.0 += dx;
            sum.1 += dy;
        }
        assert_eq!(sum, (3, 3));

        let mut single = MotionAccumulator::new();
        assert_eq!(single.push(0.4, 0.6), (0, 0));
        assert_eq!(single.push(0.4, 0.6), (0, 1));
        assert!((single.remainder().0 - 0.8).abs() < 1e-9);
        assert!((single.remainder().1 - 0.2).abs() < 1e-9);
        single.reset();
        assert_eq!(single.push(-1.25, 2.5), (-1, 2));
        single.reset();
        assert_eq!(single.remainder(), (0.0, 0.0));
        assert_eq!(single.push(0.4, 0.4), (0, 0));
    }

    #[test]
    fn key_repeat_schedules_initial_delay_then_interval_and_cancels_cleanly() {
        let mut repeat = KeyRepeatState::new(RepeatConfig::default());
        assert_eq!(repeat.active_code(), None);
        assert_eq!(repeat.on_tick(Duration::from_millis(100)), None);

        repeat.on_key_down(30, Duration::from_millis(100));
        assert_eq!(repeat.active_code(), Some(30));
        assert_eq!(repeat.next_deadline(), Some(Duration::from_millis(600)));
        assert_eq!(repeat.on_tick(Duration::from_millis(599)), None);
        assert_eq!(repeat.on_tick(Duration::from_millis(600)), Some(30));
        assert_eq!(repeat.next_deadline(), Some(Duration::from_millis(632)));
        assert_eq!(repeat.on_tick(Duration::from_millis(631)), None);
        assert_eq!(repeat.on_tick(Duration::from_millis(632)), Some(30));

        // 松键立即取消连发。
        repeat.on_key_up(30);
        assert_eq!(repeat.active_code(), None);
        assert_eq!(repeat.next_deadline(), None);
        assert_eq!(repeat.on_tick(Duration::from_millis(700)), None);

        // 新按键替换旧活动键并重新等待初始延迟。
        repeat.on_key_down(31, Duration::from_millis(1000));
        repeat.on_key_down(32, Duration::from_millis(1100));
        assert_eq!(repeat.active_code(), Some(32));
        assert_eq!(repeat.next_deadline(), Some(Duration::from_millis(1600)));
        assert_eq!(repeat.on_tick(Duration::from_millis(1600)), Some(32));

        // release_all / disconnect / cancel 都彻底停止连发。
        repeat.release_all();
        assert_eq!(repeat.next_deadline(), None);
        repeat.on_key_down(33, Duration::from_millis(2000));
        repeat.disconnect();
        assert_eq!(repeat.on_tick(Duration::from_millis(9000)), None);
        repeat.on_key_down(34, Duration::from_millis(3000));
        repeat.cancel();
        assert_eq!(repeat.active_code(), None);
    }

    #[test]
    fn uipi_zero_return_guard_is_bounded_and_surfaces_elevated_window_notice() {
        let calls = Cell::new(0u32);
        let mut guard = SendInputGuard::new(SendInputPolicy::default());
        let outcome = guard.send(
            || {
                calls.set(calls.get() + 1);
                0
            },
            1,
        );
        assert_eq!(calls.get(), 2, "must retry at most once, never loop forever");
        assert_eq!(outcome, SendInputOutcome::BlockedByUipi { attempts: 2, notice: UIPI_PERMISSION_HINT });
        assert!(guard.warning_active());
        assert_eq!(guard.consecutive_zero_returns(), 1);
        assert!(UIPI_PERMISSION_HINT.contains("elevated"));

        // 连续第二次仍被拦截：依然每次只尝试 2 次并累加告警计数。
        let outcome = guard.send(
            || {
                calls.set(calls.get() + 1);
                0
            },
            1,
        );
        assert_eq!(calls.get(), 4);
        assert_eq!(outcome, SendInputOutcome::BlockedByUipi { attempts: 2, notice: UIPI_PERMISSION_HINT });
        assert_eq!(guard.consecutive_zero_returns(), 2);

        // 恢复正常投递后清除告警状态。
        let outcome = guard.send(
            || {
                calls.set(calls.get() + 1);
                1
            },
            1,
        );
        assert_eq!(outcome, SendInputOutcome::Delivered { attempts: 1 });
        assert!(!guard.warning_active());
        assert_eq!(guard.consecutive_zero_returns(), 0);
    }

    #[test]
    fn send_input_policy_supports_single_attempt_and_partial_array_failure() {
        let calls = Cell::new(0u32);
        let mut single = SendInputGuard::new(SendInputPolicy { max_attempts: 1 });
        let outcome = single.send(
            || {
                calls.set(calls.get() + 1);
                0
            },
            1,
        );
        assert_eq!(calls.get(), 1);
        assert_eq!(outcome, SendInputOutcome::BlockedByUipi { attempts: 1, notice: UIPI_PERMISSION_HINT });

        let zero_policy = SendInputGuard::new(SendInputPolicy { max_attempts: 0 });
        let mut zero_policy = zero_policy;
        let outcome = zero_policy.send(|| 0, 1);
        assert_eq!(outcome, SendInputOutcome::BlockedByUipi { attempts: 1, notice: UIPI_PERMISSION_HINT });

        let mut partial = SendInputGuard::new(SendInputPolicy::default());
        let mut first = true;
        let outcome = partial.send(
            || {
                if first {
                    first = false;
                    1
                } else {
                    2
                }
            },
            2,
        );
        assert_eq!(outcome, SendInputOutcome::Delivered { attempts: 2 });
    }
}
