//! Bounded macOS diagnostics. No free-form hardware or error strings cross IPC.
use crate::CalibrationPhase;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SleepValue<T> {
    Value(T),
    Missing { reason: MissingReason },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MissingReason {
    NoSample,
    ReadFailed,
    BatteryMissing,
    NotReported,
    LimitOff,
    AwaitingWake,
    NoController,
    NoReadback,
    SleepHeld,
    ClockChanged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChargeState {
    Charging,
    NotCharging,
    Discharging,
    Full,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum TemporaryOperation {
    None,
    Paused,
    Hold,
    TopUp,
    ChargeTo { target: u8 },
    Discharge { target: u8 },
    Calibration { phase: CalibrationPhase },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SleepSample {
    pub at_ms: i64,
    pub percent: SleepValue<u8>,
    pub on_ac: SleepValue<bool>,
    pub state: SleepValue<ChargeState>,
    pub saved_limit: SleepValue<u8>,
    pub temporary: TemporaryOperation,
    pub heat_paused: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SleepPreparation {
    Held,
    Prepared,
    Error,
    NoController,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Reconciliation {
    Applied,
    Unchanged,
    Error,
    Unverified { reason: MissingReason },
}

/// Times are Unix milliseconds. The gap connects samples, not power notifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SleepCycle {
    pub requested_at_ms: i64,
    pub before_request: SleepValue<SleepSample>,
    pub sleep_held: bool,
    pub held_samples: u32,
    pub preparation: SleepPreparation,
    pub last_before_wake: SleepValue<SleepSample>,
    pub wake_at_ms: SleepValue<i64>,
    pub after_wake: SleepValue<SleepSample>,
    pub observation_gap_ms: SleepValue<i64>,
    pub first_reconciliation: SleepValue<Reconciliation>,
}
