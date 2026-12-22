use chrono::{DateTime, TimeDelta, Utc};
use serde::Serialize;

use crate::ebus::WaterTemp;

pub(crate) const POLL_PERIOD: std::time::Duration = std::time::Duration::from_secs(10);
pub(crate) const IO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
pub(crate) const METER_STEP_LITRES: f64 = 10.0;
pub(crate) const OUTLET_CUTOFF_C: f64 = 40.0;
pub(crate) const LIVE_METER_GAP: TimeDelta = TimeDelta::seconds(25);
pub(crate) const RANGE_METER_AGE: TimeDelta = TimeDelta::seconds(60);
pub(crate) const COMPRESSOR: &str = "Warm_Water_Compressor_active";
pub(crate) const OVERRUN: &str = "Warm_Water_Overrun";

pub(crate) fn is_non_dhw_normal(value: &str) -> bool {
    matches!(
        value,
        "Standby"
            | "Heating_Compressor_active"
            | "Heating_Compressor_blocked"
            | "Heating_Compressor_shutdown"
            | "Heating_Overrun"
            | "Heating_Prerun"
    )
}

pub(crate) fn is_non_dhw_status(value: &str) -> bool {
    is_non_dhw_normal(value) || matches!(value, "Deicing_active" | "Frost_protection")
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct MeterSample {
    pub time: DateTime<Utc>,
    pub volume: Option<f64>,
    pub t1: Option<f64>,
    pub flow: Option<f64>,
}

impl MeterSample {
    pub(crate) fn decode(row: &tokio_postgres::Row) -> Result<Self, tokio_postgres::Error> {
        Ok(Self {
            time: row.try_get(0)?,
            volume: row.try_get(1)?,
            t1: row.try_get(2)?,
            flow: row.try_get(3)?,
        })
    }

    pub(crate) fn fresh_at(self, now: DateTime<Utc>) -> bool {
        (TimeDelta::zero()..=LIVE_METER_GAP).contains(&(now - self.time))
    }

    pub(crate) fn range_fresh_at(self, now: DateTime<Utc>) -> bool {
        (TimeDelta::zero()..=RANGE_METER_AGE).contains(&(now - self.time))
    }

    pub(crate) fn register(self) -> Option<f64> {
        self.volume.filter(|v| v.is_finite() && *v >= 0.)
    }

    pub(crate) fn validated(self) -> Option<ValidMeterSample> {
        Some(ValidMeterSample {
            time: self.time,
            volume: self.register()?,
            t1: self.t1.and_then(WaterTemp::new)?,
            flow: self.flow.filter(|v| v.is_finite() && *v >= 0.)?,
        })
    }

    pub(crate) fn registered(self) -> Option<RegisteredMeterSample> {
        Some(RegisteredMeterSample {
            time: self.time,
            volume: self.register()?,
            t1: self.t1.and_then(WaterTemp::new),
            flow: self.flow.filter(|v| v.is_finite() && *v >= 0.),
        })
    }

    #[cfg(test)]
    pub(crate) fn inputs(self) -> Option<(f64, f64, f64)> {
        self.validated()
            .map(|v| (v.volume(), v.t1().celsius(), v.flow()))
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ValidMeterSample {
    time: DateTime<Utc>,
    volume: f64,
    t1: WaterTemp,
    flow: f64,
}

impl ValidMeterSample {
    pub(crate) fn time(self) -> DateTime<Utc> {
        self.time
    }

    pub(crate) fn volume(self) -> f64 {
        self.volume
    }

    pub(crate) fn t1(self) -> WaterTemp {
        self.t1
    }

    pub(crate) fn flow(self) -> f64 {
        self.flow
    }

    pub(crate) fn fresh_at(self, now: DateTime<Utc>) -> bool {
        (TimeDelta::zero()..=LIVE_METER_GAP).contains(&(now - self.time))
    }

    pub(crate) fn follows(self, previous: Self) -> bool {
        let elapsed = self.time - previous.time;
        (TimeDelta::zero()..=LIVE_METER_GAP).contains(&elapsed)
            && self.volume >= previous.volume
            && (elapsed > TimeDelta::zero() || self.volume == previous.volume)
    }

    pub(crate) fn as_sample(self) -> MeterSample {
        MeterSample {
            time: self.time,
            volume: Some(self.volume),
            t1: Some(self.t1.celsius()),
            flow: Some(self.flow),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct RegisteredMeterSample {
    time: DateTime<Utc>,
    volume: f64,
    t1: Option<WaterTemp>,
    flow: Option<f64>,
}

impl RegisteredMeterSample {
    pub(crate) fn time(self) -> DateTime<Utc> {
        self.time
    }

    pub(crate) fn volume(self) -> f64 {
        self.volume
    }

    pub(crate) fn t1(self) -> Option<WaterTemp> {
        self.t1
    }

    pub(crate) fn flow(self) -> Option<f64> {
        self.flow
    }

    pub(crate) fn range_fresh_at(self, now: DateTime<Utc>) -> bool {
        (TimeDelta::zero()..=RANGE_METER_AGE).contains(&(now - self.time))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub(crate) struct LitresRange {
    pub min: f64,
    pub max: f64,
}
