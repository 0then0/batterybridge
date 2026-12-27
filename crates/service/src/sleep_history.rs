//! Observations from existing monitor reads and policy attempts only.
use batterybridge_core::{MissingReason::*, SleepValue::*, policy::Policy, *};
use batterybridge_platform::Platform;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

const CAPACITY: usize = 20;
type Reading = SleepValue<SleepSample>;

#[derive(Default)]
pub(super) struct SleepHistory {
    cycles: VecDeque<SleepCycle>,
    pub(super) observer: SleepObserver,
}

#[derive(Clone, Default)]
pub struct SleepObserver(Arc<Mutex<Option<Reading>>>);

impl SleepObserver {
    pub fn notice(&self) -> SleepNotice {
        let reading = self.0.lock().unwrap();
        SleepNotice {
            at_ms: chrono::Utc::now().timestamp_millis(),
            before: reading.unwrap_or(missing(NoSample)),
        }
    }
}

/// The monitor read on the policy thread can finish while the sleep event
/// waits in the queue. Copy the last observation on the notification thread.
pub struct SleepNotice {
    pub(super) at_ms: i64,
    pub(super) before: Reading,
}

fn missing<T>(reason: MissingReason) -> SleepValue<T> {
    Missing { reason }
}

fn sample(battery: &BatteryStatus, policy: &Policy) -> SleepSample {
    let runtime = &policy.runtime;
    let temporary = if runtime.paused {
        TemporaryOperation::Paused
    } else if runtime.holding {
        TemporaryOperation::Hold
    } else if let Some(cycle) = &runtime.calibration {
        TemporaryOperation::Calibration { phase: cycle.phase }
    } else if policy.top_up {
        TemporaryOperation::TopUp
    } else if let Some(target) = runtime.charge_target {
        TemporaryOperation::ChargeTo { target }
    } else if let Some(target) = policy.discharge_target {
        TemporaryOperation::Discharge { target }
    } else {
        TemporaryOperation::None
    };
    SleepSample {
        at_ms: chrono::Utc::now().timestamp_millis(),
        percent: battery.percent.map_or(missing(NotReported), Value),
        on_ac: battery.on_ac.map_or(missing(NotReported), Value),
        state: match battery.state.as_str() {
            "charging" => Value(ChargeState::Charging),
            "not charging" => Value(ChargeState::NotCharging),
            "discharging" => Value(ChargeState::Discharging),
            "full" => Value(ChargeState::Full),
            _ => missing(NotReported),
        },
        saved_limit: policy.config.charge_limit.map_or(missing(LimitOff), Value),
        temporary,
        heat_paused: runtime.heat_paused,
    }
}

fn has_percent(reading: Reading) -> bool {
    matches!(
        reading,
        Value(SleepSample {
            percent: Value(_),
            ..
        })
    )
}

fn gap(cycle: &SleepCycle) -> SleepValue<i64> {
    if cycle.preparation == SleepPreparation::Held {
        return missing(SleepHeld);
    }
    match (cycle.last_before_wake, cycle.after_wake) {
        (Missing { reason }, _) | (_, Missing { reason }) => Missing { reason },
        (Value(before), Value(after)) => match after.at_ms.checked_sub(before.at_ms) {
            Some(ms) if ms >= 0 => Value(ms),
            _ => missing(ClockChanged),
        },
    }
}

impl SleepHistory {
    pub fn snapshot(&self) -> Vec<SleepCycle> {
        self.cycles.iter().copied().collect()
    }

    pub fn request(&mut self, notice: SleepNotice) {
        if self
            .cycles
            .back()
            .is_some_and(|c| matches!(c.wake_at_ms, Missing { .. }))
        {
            return;
        }
        let SleepNotice { at_ms, before } = notice;
        if self.cycles.len() == CAPACITY {
            self.cycles.pop_front();
        }
        self.cycles.push_back(SleepCycle {
            requested_at_ms: at_ms,
            before_request: before,
            sleep_held: false,
            held_samples: 0,
            preparation: SleepPreparation::Held,
            last_before_wake: self.observer.0.lock().unwrap().unwrap_or(before),
            wake_at_ms: missing(AwaitingWake),
            after_wake: missing(AwaitingWake),
            observation_gap_ms: missing(AwaitingWake),
            first_reconciliation: missing(AwaitingWake),
        });
    }

    pub fn prepared(&mut self, result: SleepPreparation) {
        if let Some(cycle) = self.cycles.back_mut() {
            cycle.sleep_held |= result == SleepPreparation::Held;
            // Do not erase a preparation failure on a repeated sleep notice.
            if cycle.preparation != SleepPreparation::Error {
                cycle.preparation = result;
            }
        }
    }

    pub fn wake(&mut self, at_ms: i64, controller: bool) {
        let Some(cycle) = self.cycles.back_mut() else {
            return;
        };
        if matches!(cycle.wake_at_ms, Value(_)) {
            return;
        }
        *self.observer.0.lock().unwrap() = None;
        cycle.wake_at_ms = Value(at_ms);
        cycle.after_wake = Missing {
            reason: if controller { NoSample } else { NoController },
        };
        cycle.observation_gap_ms = gap(cycle);
        if !controller {
            cycle.first_reconciliation = Value(Reconciliation::Unverified {
                reason: NoController,
            });
        }
    }

    pub fn read(
        &mut self,
        platform: &Platform,
        policy: &Policy,
        held: bool,
    ) -> Result<Vec<BatteryStatus>> {
        let read = platform.monitor.batteries();
        if cfg!(any(target_os = "macos", test)) {
            self.observe(&read, policy, held);
        }
        read
    }

    fn observe(&mut self, read: &Result<Vec<BatteryStatus>>, policy: &Policy, held: bool) {
        let mut latest = self.observer.0.lock().unwrap();
        let reading = match read {
            Err(_) => missing(ReadFailed),
            Ok(batteries) => match batteries.first() {
                Some(battery) => Value(sample(battery, policy)),
                None => missing(BatteryMissing),
            },
        };
        // Keep the latest percentage across failed reads. A partial observation
        // is still useful if no percentage has been available since wake.
        match (*latest, reading) {
            (Some(Value(_)), Missing { .. }) => {}
            (Some(previous), _) if has_percent(previous) && !has_percent(reading) => {}
            _ => *latest = Some(reading),
        }
        let Some(cycle) = self.cycles.back_mut() else {
            return;
        };
        if matches!(cycle.wake_at_ms, Missing { .. }) {
            if held && matches!(reading, Value(_)) {
                cycle.held_samples = cycle.held_samples.saturating_add(1);
            }
            cycle.last_before_wake = latest.unwrap_or(reading);
        } else if !has_percent(cycle.after_wake)
            && (has_percent(reading) || matches!(cycle.after_wake, Missing { .. }))
        {
            cycle.after_wake = reading;
            cycle.observation_gap_ms = gap(cycle);
        }
    }

    pub fn awaiting_attempt(&self) -> bool {
        self.cycles.back().is_some_and(|c| {
            matches!(c.wake_at_ms, Value(_)) && matches!(c.first_reconciliation, Missing { .. })
        })
    }

    pub fn attempted(&mut self, result: &Result<()>, changed: Option<bool>) {
        let Some(cycle) = self.cycles.back_mut() else {
            return;
        };
        cycle.first_reconciliation = Value(match (result, changed) {
            (Err(_), _) => match cycle.after_wake {
                Missing { reason } => Reconciliation::Unverified { reason },
                Value(SleepSample {
                    percent: Missing { reason },
                    ..
                }) if matches!(result, Err(Error::BackendUnavailable(_))) => {
                    Reconciliation::Unverified { reason }
                }
                _ => Reconciliation::Error,
            },
            (Ok(()), None) => Reconciliation::Unverified { reason: NoReadback },
            (Ok(()), Some(true)) => Reconciliation::Applied,
            (Ok(()), Some(false)) => Reconciliation::Unchanged,
        });
    }
}
