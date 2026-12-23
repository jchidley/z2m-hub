use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use serde::Serialize;
use tokio::time::Instant;
use tracing::info;

use crate::config::DhwConfig;
use crate::dhw_draw::Balance;
use crate::dhw_gap::{self, GapAnchor, GapEstimate, RestartRange};
use crate::dhw_hot;
use crate::dhw_types::{LitresRange, MeterSample, ValidMeterSample};
use crate::ebus::{ChargeStatus, ObservedCharge, WaterTemp};
use crate::pg::{DhwCheckpoint, DhwWriteRow};

const HEAT_OBSERVATION_GAP: TimeDelta = TimeDelta::minutes(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DhwChargeState {
    Full,
    Partial,
    Standby,
    ChargingBelow,
    ChargingUniform,
}

impl std::fmt::Display for DhwChargeState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Full => write!(f, "full"),
            Self::Partial => write!(f, "partial"),
            Self::Standby => write!(f, "standby"),
            Self::ChargingBelow => write!(f, "charging_below"),
            Self::ChargingUniform => write!(f, "charging_uniform"),
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum IdleState {
    Full,
    Partial,
    Standby,
}

#[derive(Debug, Clone, Copy)]
enum ChargePhase {
    UntrackedActive,
    Untracked,
    Idle {
        state: IdleState,
        crossover_achieved: bool,
    },
    Active {
        t1_at_start: WaterTemp,
        had_draw: bool,
        crossover: Option<Balance>,
    },
}

#[derive(Debug, Clone, Copy)]
enum Quantity {
    Known(Balance),
    Range(RestartRange),
    Gap(GapEstimate),
    Unknown,
}

impl Quantity {
    pub(crate) fn litres(self) -> Option<f64> {
        match self {
            Self::Known(b) => Some(b.litres()),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum DisplayEstimate {
    Point(f64),
    Range(LitresRange),
}

#[derive(Clone, Copy)]
struct ChargeEnd {
    outlet: WaterTemp,
    observed: Instant,
    age_at_observation: Duration,
}

#[cfg_attr(test, derive(Clone))]
pub(crate) struct DhwState {
    full_litres: f64,
    quantity: Quantity,
    last_known: Option<(DateTime<Utc>, DisplayEstimate)>,
    cursor: Option<ValidMeterSample>,
    last_heat: Option<DateTime<Utc>>,
    suspended_gap: Option<GapEstimate>,
    gap_anchor: Option<GapAnchor>,
    pending_write: bool,
    hot_reference_at: Option<DateTime<Utc>>,
    last_dhw_heating_at: Option<DateTime<Utc>>,
    last_verified_full_at: Option<DateTime<Utc>>,
    last_meter_time: Option<DateTime<Utc>>,

    charge_end: Option<ChargeEnd>,
    effective_t1: f64,

    current_hwc: Option<WaterTemp>,

    charge_phase: ChargePhase,
    charge_status_unavailable: bool,
}

pub(crate) struct DhwView {
    pub litres: Option<f64>,
    pub range: Option<(DateTime<Utc>, LitresRange)>,
    pub last_known: Option<(DateTime<Utc>, DisplayEstimate)>,
    pub full_litres: f64,
    pub hot_reference_at: Option<DateTime<Utc>>,
    pub last_dhw_heating_at: Option<DateTime<Utc>>,
    pub last_verified_full_at: Option<DateTime<Utc>>,
    pub multical_timestamp: Option<String>,
    pub multical_stale: bool,
    pub charge_status_unavailable: bool,
    pub current_hwc: Option<WaterTemp>,
    pub effective_t1: f64,
    pub current_t1: Option<WaterTemp>,
    pub charge_state: DhwChargeState,
    pub crossover_achieved: bool,
}

impl DhwState {
    pub(crate) fn view(&self, now: DateTime<Utc>) -> DhwView {
        let multical_stale = self.multical_stale_at(now);
        DhwView {
            litres: self.quantity.litres().filter(|_| !multical_stale),
            range: visible_dhw_range(self, now),
            last_known: self.last_known,
            full_litres: self.full_litres,
            hot_reference_at: self.hot_reference_at,
            last_dhw_heating_at: self.last_dhw_heating_at,
            last_verified_full_at: self.last_verified_full_at,
            multical_timestamp: self
                .last_sample()
                .map(ValidMeterSample::time)
                .or(self.last_meter_time)
                .map(|at| at.to_rfc3339()),
            multical_stale,
            charge_status_unavailable: self.charge_status_unavailable,
            current_hwc: self.current_hwc,
            effective_t1: self.effective_t1,
            current_t1: self.last_sample().map(ValidMeterSample::t1),
            charge_state: self.charge_state(),
            crossover_achieved: self.crossover_achieved(),
        }
    }

    pub(crate) fn new(full_litres: f64) -> Self {
        Self {
            full_litres,
            quantity: Quantity::Unknown,
            last_known: None,
            cursor: None,
            last_heat: None,
            suspended_gap: None,
            gap_anchor: None,
            pending_write: false,
            hot_reference_at: None,
            last_dhw_heating_at: None,
            last_verified_full_at: None,
            last_meter_time: None,
            charge_end: None,
            effective_t1: 0.0,
            current_hwc: None,
            charge_phase: ChargePhase::Untracked,
            charge_status_unavailable: true,
        }
    }

    fn last_sample(&self) -> Option<ValidMeterSample> {
        match self.quantity {
            Quantity::Known(b) => Some(b.sample()),
            _ => self.cursor,
        }
    }

    fn charge_state(&self) -> DhwChargeState {
        match self.charge_phase {
            ChargePhase::Untracked => DhwChargeState::Standby,
            ChargePhase::UntrackedActive
            | ChargePhase::Active {
                crossover: None, ..
            } => DhwChargeState::ChargingBelow,
            ChargePhase::Active {
                crossover: Some(_), ..
            } => DhwChargeState::ChargingUniform,
            ChargePhase::Idle { state, .. } => match state {
                IdleState::Full => DhwChargeState::Full,
                IdleState::Partial => DhwChargeState::Partial,
                IdleState::Standby => DhwChargeState::Standby,
            },
        }
    }

    fn clear_quantity(&mut self) {
        if let Quantity::Gap(estimate) = self.quantity {
            self.suspended_gap = Some(estimate);
        }
        self.quantity = Quantity::Unknown;
    }

    fn install_gap(&mut self, estimate: GapEstimate) {
        self.clear_quantity();
        let reconciled = match self.suspended_gap {
            Some(old) => estimate.reconcile(old, self.current_hwc),
            None => Some(estimate),
        };
        if let Some(gap) = reconciled {
            self.suspended_gap = None;
            self.quantity = Quantity::Gap(gap);
        }
    }

    fn crossover_achieved(&self) -> bool {
        match self.charge_phase {
            ChargePhase::Untracked | ChargePhase::UntrackedActive => false,
            ChargePhase::Idle {
                crossover_achieved, ..
            } => crossover_achieved,
            ChargePhase::Active { crossover, .. } => crossover.is_some(),
        }
    }

    fn storage_unavailable(&self) -> bool {
        self.current_hwc.is_none()
    }

    fn multical_stale_at(&self, now: DateTime<Utc>) -> bool {
        match self.quantity {
            Quantity::Gap(estimate) => !estimate.meter_fresh_at(now),
            _ => self
                .last_sample()
                .is_none_or(|sample| !sample.fresh_at(now)),
        }
    }

    pub(crate) fn checkpoint(&self) -> DhwCheckpoint {
        let Quantity::Known(balance) = self.quantity else {
            return DhwCheckpoint::Unknown;
        };
        DhwCheckpoint::Known(DhwWriteRow {
            remaining_litres: balance.litres(),
            model_version: 4,
            t1: balance.sample().t1().celsius(),
            hwc_storage: self.current_hwc.map(WaterTemp::celsius),
            effective_t1: self.effective_t1,
            charge_state: if self.charge_status_unavailable || self.storage_unavailable() {
                "unknown".into()
            } else {
                self.charge_state().to_string()
            },
            crossover: self.crossover_achieved(),
            bottom_zone_hot: self.current_hwc.map(|temp| temp.celsius() > 30.0),
        })
    }
}

fn visible_dhw_range(s: &DhwState, now: DateTime<Utc>) -> Option<(DateTime<Utc>, LitresRange)> {
    match s.quantity {
        Quantity::Range(range)
            if !s.multical_stale_at(now)
                && !s.storage_unavailable()
                && !s.charge_status_unavailable =>
        {
            Some((
                s.last_sample().filter(|m| m.fresh_at(now))?.time(),
                range.litres,
            ))
        }
        Quantity::Gap(estimate)
            if estimate.fresh_at(now, !s.charge_status_unavailable, s.current_hwc.is_some()) =>
        {
            Some((estimate.sample_time(), estimate.litres()))
        }
        _ => None,
    }
}

fn apply_standby_decay(s: &mut DhwState, cfg: &DhwConfig, now: Instant) {
    let Some(end) = s.charge_end else {
        return;
    };
    let elapsed = end.age_at_observation + now.duration_since(end.observed);
    let hours = elapsed.as_secs_f64() / 3600.;
    s.effective_t1 = end.outlet.celsius() - cfg.t1_decay_rate * hours;

    if s.effective_t1 < cfg.reduced_t1 || hours >= 2.0 {
        if let ChargePhase::Idle { state, .. } = &mut s.charge_phase {
            *state = IdleState::Standby;
        }
    }
}

fn partial_charge_litres(prior: f64, capacity: f64, gap: f64, cfg: &DhwConfig) -> f64 {
    let target = prior.max(capacity.min(177.0));
    if gap <= cfg.gap_dissolved {
        target
    } else if gap >= cfg.gap_sharp {
        prior
    } else {
        prior + (target - prior) * (cfg.gap_sharp - gap) / (cfg.gap_sharp - cfg.gap_dissolved)
    }
}

fn apply_autoload(current: f64, recommended: f64, min: f64, max: f64) -> Option<f64> {
    if recommended >= min && recommended <= max {
        Some(current.max(recommended))
    } else {
        None
    }
}

fn forget_charge(s: &mut DhwState) {
    s.charge_phase = ChargePhase::Untracked;
}

pub(crate) fn break_dhw_continuity(s: &mut DhwState) {
    s.pending_write |= s.quantity.litres().is_some();
    s.clear_quantity();
    s.hot_reference_at = None;
    s.charge_end = None;
    forget_charge(s);
}

fn invalidate_dhw(s: &mut DhwState, reason: &str) {
    if !matches!(s.quantity, Quantity::Unknown) {
        info!("DHW estimate invalidated: {reason}");
    }
    break_dhw_continuity(s);
}

fn advance_intermediate_rows(s: &mut DhwState, cfg: &DhwConfig, rows: &[MeterSample]) -> bool {
    let Some((_, earlier)) = rows.split_last() else {
        return false;
    };
    // Register recovery accepts older samples and partial intermediate rows.
    // Its cursor is independent of the point balance's freshness and validity.
    if let Quantity::Gap(gap) = &mut s.quantity {
        let from = gap.sample_time();
        for &row in earlier.iter().filter(|row| row.time > from) {
            if !gap.advance(row, None, cfg) {
                s.clear_quantity();
                break;
            }
        }
        return false;
    }
    let Some(old) = s.last_sample() else {
        return false;
    };
    let mut write = false;
    for &raw in earlier.iter().filter(|m| m.time > old.time()) {
        let Some(m) = raw.validated() else {
            invalidate_dhw(s, "intermediate meter sample broke continuity");
            return s.pending_write;
        };
        let p = s.last_sample().unwrap();
        if !m.follows(p) {
            invalidate_dhw(s, "intermediate meter sample broke continuity");
            return s.pending_write;
        }
        if let ChargePhase::Active { had_draw, .. } = &mut s.charge_phase {
            if m.flow() != 0. || p.volume() != m.volume() {
                *had_draw = true;
            }
        }
        if let Quantity::Known(b) = &mut s.quantity {
            let before = b.litres();
            if !b.advance_intermediate(raw, cfg) {
                invalidate_dhw(s, "intermediate meter sample rejected by draw balance");
                return s.pending_write;
            }
            write |= before != b.litres()
                || p.volume() != m.volume()
                || (p.flow() != 0. && m.flow() == 0.);
        }
        if let ChargePhase::Active {
            crossover: Some(b), ..
        } = &mut s.charge_phase
        {
            if !b.advance_intermediate(raw, cfg) {
                forget_charge(s);
            }
        }
        let still_supported = match &mut s.quantity {
            Quantity::Range(range) => range.still_supported_meter(m),
            _ => true,
        };
        if !still_supported {
            s.clear_quantity();
        }
        s.cursor = Some(m);
    }
    write
}

#[cfg(test)]
fn apply_dhw_sample(
    s: &mut DhwState,
    cfg: &DhwConfig,
    sample: Option<MeterSample>,
    now: DateTime<Utc>,
    status: ChargeStatus,
    lower: Option<WaterTemp>,
) -> bool {
    apply_dhw_sample_at(s, cfg, sample, now, Instant::now(), status, lower)
}

fn apply_dhw_sample_at(
    s: &mut DhwState,
    cfg: &DhwConfig,
    sample: Option<MeterSample>,
    now: DateTime<Utc>,
    tick: Instant,
    status: ChargeStatus,
    lower: Option<WaterTemp>,
) -> bool {
    if status == ChargeStatus::Active {
        s.gap_anchor = None;
        s.suspended_gap = None;
        if matches!(s.quantity, Quantity::Gap(_)) {
            s.quantity = Quantity::Unknown;
        }
    }
    s.charge_status_unavailable = status == ChargeStatus::Unknown;
    s.current_hwc = lower;
    if let Some(m) = sample {
        s.last_meter_time = Some(m.time);
    }
    let previous = s.last_sample();
    let register_range = matches!(s.quantity, Quantity::Gap(_));
    let meter_fresh = |m: MeterSample| {
        if register_range {
            m.range_fresh_at(now)
        } else {
            m.fresh_at(now)
        }
    };
    s.cursor = sample
        .filter(|m| meter_fresh(*m))
        .and_then(MeterSample::validated);
    let Some(m) = s.cursor else {
        let reason = match sample {
            None => "no meter sample returned",
            Some(m) if !meter_fresh(m) => "meter sample outside freshness limit",
            Some(_) => "invalid meter values",
        };
        invalidate_dhw(s, reason);
        return s.pending_write;
    };
    let volume = m.volume();
    let t1 = m.t1().celsius();
    let flow = m.flow();
    if !register_range
        && previous.is_some_and(|p| !m.follows(p) || (p.time() == m.time() && m != p))
    {
        invalidate_dhw(s, "meter samples broke continuity");
    } else if !register_range && s.last_heat.is_some_and(|t| now - t > HEAT_OBSERVATION_GAP) {
        invalidate_dhw(s, "live heat observations expired");
    }
    let heat = lower.zip(status.observed());
    if heat.is_some() {
        s.last_heat = Some(now);
    }
    let previous_flow = previous.map_or(0., ValidMeterSample::flow);
    let stepped = previous.is_some_and(|v| volume > v.volume());
    let overlap = flow > 0. || previous_flow > 0. || stepped;
    if let Quantity::Range(range) = s.quantity {
        if flow > 0.
            || status != ChargeStatus::Idle
            || !lower.is_some_and(|v| range.still_supported(volume, m.t1(), v))
        {
            s.clear_quantity();
        }
    }
    if let Quantity::Gap(estimate) = &mut s.quantity {
        // A recent history check supports a range through a missed live eBUS
        // poll. Any observed DHW operation or contradictory sample clears it.
        if !estimate.advance(m.as_sample(), lower, cfg) {
            s.clear_quantity();
        }
    }
    let before = s.quantity.litres();
    if let Quantity::Known(b) = &mut s.quantity {
        if !b.advance(m.as_sample(), lower, cfg) {
            invalidate_dhw(s, "meter sample rejected by draw balance");
            return s.pending_write;
        }
    }
    if let ChargePhase::Active {
        crossover: Some(candidate),
        ..
    } = &mut s.charge_phase
    {
        if !candidate.advance(m.as_sample(), lower, cfg) {
            forget_charge(s);
        }
    }
    let mut write = s.pending_write
        || (before.is_some()
            && (s.quantity.litres() != before || stepped || (previous_flow > 0. && flow == 0.)));
    let Some((hwc, observed)) = heat else {
        forget_charge(s);
        return write;
    };
    let hwc_c = hwc.celsius();
    match observed {
        ObservedCharge::Active => {
            if matches!(s.charge_phase, ChargePhase::Idle { .. }) {
                s.charge_phase = ChargePhase::Active {
                    t1_at_start: m.t1(),
                    had_draw: false,
                    crossover: None,
                };
            }
            if let ChargePhase::Active {
                t1_at_start,
                had_draw,
                crossover,
            } = &mut s.charge_phase
            {
                *had_draw |= overlap;
                if crossover.is_none()
                    && hwc_c >= t1_at_start.celsius()
                    && hwc_c >= 45.
                    && t1 >= 44.
                    && !overlap
                {
                    *crossover = Balance::new(m, s.full_litres);
                }
            }
            if matches!(s.charge_phase, ChargePhase::Untracked) {
                s.charge_phase = ChargePhase::UntrackedActive;
            }
        }
        ObservedCharge::Idle => {
            match s.charge_phase {
                ChargePhase::Active {
                    had_draw,
                    crossover,
                    ..
                } => {
                    if let Some(candidate) = crossover.filter(|_| hwc_c >= 45. && t1 >= 44.) {
                        s.quantity = Quantity::Known(candidate);
                        s.last_verified_full_at = Some(now);
                        s.charge_phase = ChargePhase::Idle {
                            state: if candidate.litres() == s.full_litres {
                                IdleState::Full
                            } else {
                                IdleState::Partial
                            },
                            crossover_achieved: true,
                        };
                        write = true;
                    } else {
                        if let Quantity::Known(b) = &mut s.quantity {
                            if !had_draw && !overlap && t1 >= 44. && hwc_c >= 40. {
                                b.credit_charge(partial_charge_litres(
                                    b.litres(),
                                    s.full_litres,
                                    t1 - hwc_c,
                                    cfg,
                                ));
                            }
                            write = true;
                        }
                        s.charge_phase = ChargePhase::Idle {
                            state: IdleState::Partial,
                            crossover_achieved: false,
                        };
                    }
                    s.hot_reference_at = None;
                    s.charge_end = Some(ChargeEnd {
                        outlet: m.t1(),
                        observed: tick,
                        age_at_observation: Duration::ZERO,
                    });
                    s.effective_t1 = t1;
                }
                ChargePhase::Untracked | ChargePhase::UntrackedActive => {
                    s.charge_phase = ChargePhase::Idle {
                        state: IdleState::Standby,
                        crossover_achieved: false,
                    };
                }
                ChargePhase::Idle { .. } => {}
            }
            if flow == 0. {
                apply_standby_decay(s, cfg, tick);
            }
        }
    }
    write
}

fn apply_hot_reference(
    s: &mut DhwState,
    r: dhw_hot::Reference,
    b: Balance,
    age_at_observation: Duration,
    tick: Instant,
    cfg: &DhwConfig,
) {
    s.hot_reference_at = Some(r.at);
    s.quantity = Quantity::Known(b);
    s.charge_phase = ChargePhase::Idle {
        state: if b.litres() == s.full_litres {
            IdleState::Full
        } else {
            IdleState::Partial
        },
        crossover_achieved: false,
    };
    s.charge_end = Some(ChargeEnd {
        outlet: r.t1,
        observed: tick,
        age_at_observation,
    });
    apply_standby_decay(s, cfg, tick);
    info!(
        "DHW reference {} (lower {:.1} C, register {:.2} L): {:.1} L at meter time {}",
        r.at,
        r.lower,
        r.volume,
        b.litres(),
        b.sample().time()
    );
}

fn remember_gap_anchor(
    s: &mut DhwState,
    now: DateTime<Utc>,
    status: ChargeStatus,
    hwc: Option<WaterTemp>,
) {
    if let (ChargeStatus::Idle, Some(lower), Quantity::Known(b)) = (status, hwc, s.quantity) {
        if b.sample().fresh_at(now) {
            s.suspended_gap = None;
            s.gap_anchor = GapAnchor::new(b.sample(), b.litres(), lower);
        }
    }
}

pub(crate) fn remember_phone_estimate(s: &mut DhwState, now: DateTime<Utc>) {
    let estimate = if let (Some(q), Some(m)) = (
        s.quantity.litres(),
        s.last_sample().filter(|m| m.fresh_at(now)),
    ) {
        Some((m.time(), DisplayEstimate::Point(q)))
    } else {
        visible_dhw_range(s, now).map(|(at, bounds)| (at, DisplayEstimate::Range(bounds)))
    };
    if let Some((at, estimate)) = estimate {
        if s.last_known.is_none_or(|(last_at, _)| at >= last_at) {
            s.last_known = Some((at, estimate));
        }
    }
}

mod tracking;
pub(crate) use tracking::dhw_tracking_loop;
#[cfg(test)]
pub(crate) use tracking::persist_dhw_tick;

#[cfg(test)]
mod pg_tests;
#[cfg(test)]
pub(crate) mod tests;
