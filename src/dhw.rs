use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use serde::Serialize;
use tokio::sync::Mutex;
use tokio::time::Instant;
use tracing::{info, warn};

use crate::config::{DhwConfig, HubConfig};
use crate::dhw_draw::Balance;
use crate::dhw_gap::{self, GapAnchor, GapEstimate, RestartRange};
use crate::dhw_hot;
use crate::dhw_types::{LitresRange, MeterSample, ValidMeterSample, IO_TIMEOUT, POLL_PERIOD};
use crate::ebus::{
    get_hwc_storage_temp, read_charge_status, ChargeStatus, ObservedCharge, WaterTemp,
};
use crate::pg::{last_observed_dhw_heating, DhwCheckpoint, DhwWriteRow, PgAccess, ReconnectingPg};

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
pub(crate) enum ChargePhase {
    Untracked,
    Idle {
        crossover_achieved: bool,
    },
    Active {
        t1_at_start: WaterTemp,
        had_draw: bool,
        crossover: Option<Balance>,
    },
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Quantity {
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
    pub full_litres: f64,
    pub quantity: Quantity,
    pub last_known: Option<(DateTime<Utc>, DisplayEstimate)>,
    pub last_sample: Option<ValidMeterSample>,
    pub last_heat: Option<DateTime<Utc>>,
    suspended_gap: Option<GapEstimate>,
    pub gap_anchor: Option<GapAnchor>,
    pub pending_write: bool,
    pub hot_reference_at: Option<DateTime<Utc>>,
    pub last_dhw_heating_at: Option<DateTime<Utc>>,
    pub last_verified_full_at: Option<DateTime<Utc>>,
    pub multical_timestamp: Option<String>,

    charge_end: Option<ChargeEnd>,
    pub effective_t1: f64,

    pub current_t1: Option<WaterTemp>,
    pub current_hwc: Option<WaterTemp>,

    pub charge_phase: ChargePhase,
    pub charge_status_unavailable: bool,
    pub charge_state: DhwChargeState,
}

impl DhwState {
    pub(crate) fn new(full_litres: f64) -> Self {
        Self {
            full_litres,
            quantity: Quantity::Unknown,
            last_known: None,
            last_sample: None,
            last_heat: None,
            suspended_gap: None,
            gap_anchor: None,
            pending_write: false,
            hot_reference_at: None,
            last_dhw_heating_at: None,
            last_verified_full_at: None,
            multical_timestamp: None,
            charge_end: None,
            effective_t1: 0.0,
            current_t1: None,
            current_hwc: None,
            charge_phase: ChargePhase::Untracked,
            charge_status_unavailable: true,
            charge_state: DhwChargeState::Standby,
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

    pub(crate) fn crossover_achieved(&self) -> bool {
        match self.charge_phase {
            ChargePhase::Untracked => false,
            ChargePhase::Idle { crossover_achieved } => crossover_achieved,
            ChargePhase::Active { crossover, .. } => crossover.is_some(),
        }
    }

    pub(crate) fn storage_unavailable(&self) -> bool {
        self.current_hwc.is_none()
    }

    pub(crate) fn multical_stale_at(&self, now: DateTime<Utc>) -> bool {
        match self.quantity {
            Quantity::Gap(estimate) => !estimate.meter_fresh_at(now),
            _ => self.last_sample.is_none_or(|sample| !sample.fresh_at(now)),
        }
    }

    pub(crate) fn checkpoint(&self) -> DhwCheckpoint {
        let Quantity::Known(balance) = self.quantity else {
            return DhwCheckpoint::Unknown;
        };
        DhwCheckpoint::Known(DhwWriteRow {
            remaining_litres: balance.litres(),
            model_version: 4,
            t1: self.current_t1.map_or(0.0, WaterTemp::celsius),
            hwc_storage: self.current_hwc.map(WaterTemp::celsius),
            effective_t1: self.effective_t1,
            charge_state: if self.charge_status_unavailable || self.storage_unavailable() {
                "unknown".into()
            } else {
                self.charge_state.to_string()
            },
            crossover: self.crossover_achieved(),
            bottom_zone_hot: self.current_hwc.map(|temp| temp.celsius() > 30.0),
        })
    }
}

pub(crate) fn visible_dhw_range(
    s: &DhwState,
    now: DateTime<Utc>,
) -> Option<(DateTime<Utc>, LitresRange)> {
    match s.quantity {
        Quantity::Range(range)
            if !s.multical_stale_at(now)
                && !s.storage_unavailable()
                && !s.charge_status_unavailable =>
        {
            Some((
                s.last_sample.filter(|m| m.fresh_at(now))?.time(),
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

    let charging_active = matches!(
        s.charge_state,
        DhwChargeState::ChargingBelow | DhwChargeState::ChargingUniform
    );

    if !charging_active && s.effective_t1 < cfg.reduced_t1 {
        s.charge_state = DhwChargeState::Standby;
    }

    if !charging_active && hours >= 2.0 {
        s.charge_state = DhwChargeState::Standby;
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

pub(crate) fn advance_intermediate_rows(
    s: &mut DhwState,
    cfg: &DhwConfig,
    rows: &[MeterSample],
) -> bool {
    let (Some(old), Some((_, earlier))) = (s.last_sample, rows.split_last()) else {
        return false;
    };
    let mut write = false;
    for &raw in earlier.iter().filter(|m| m.time > old.time()) {
        let Some(m) = raw.validated() else {
            if !matches!(s.quantity, Quantity::Gap(_)) {
                invalidate_dhw(s, "intermediate meter sample broke continuity");
                return s.pending_write;
            }
            if let Quantity::Gap(estimate) = &mut s.quantity {
                if !estimate.advance(raw, None, cfg) {
                    s.clear_quantity();
                }
            }
            continue;
        };
        let p = s.last_sample.unwrap();
        if !matches!(s.quantity, Quantity::Gap(_)) && !m.follows(p) {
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
            if !b.advance(raw, None, cfg) {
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
            if !b.advance(raw, None, cfg) {
                forget_charge(s);
            }
        }
        let still_supported = match &mut s.quantity {
            Quantity::Range(range) => range.still_supported_meter(m),
            Quantity::Gap(estimate) => estimate.advance(raw, None, cfg),
            _ => true,
        };
        if !still_supported {
            s.clear_quantity();
        }
        s.last_sample = Some(m);
    }
    write
}

pub(crate) fn apply_dhw_sample(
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
        s.multical_timestamp = Some(m.time.to_rfc3339());
    }
    let previous = s.last_sample;
    let register_range = matches!(s.quantity, Quantity::Gap(_));
    let meter_fresh = |m: MeterSample| {
        if register_range {
            m.range_fresh_at(now)
        } else {
            m.fresh_at(now)
        }
    };
    s.last_sample = sample
        .filter(|m| meter_fresh(*m))
        .and_then(MeterSample::validated);
    let Some(m) = s.last_sample else {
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
    s.current_t1 = Some(m.t1());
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
            s.charge_state = if s.crossover_achieved() {
                DhwChargeState::ChargingUniform
            } else {
                DhwChargeState::ChargingBelow
            };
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
                        s.charge_state = if candidate.litres() == s.full_litres {
                            DhwChargeState::Full
                        } else {
                            DhwChargeState::Partial
                        };
                        s.charge_phase = ChargePhase::Idle {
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
                            s.charge_state = DhwChargeState::Partial;
                            write = true;
                        }
                        s.charge_phase = ChargePhase::Idle {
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
                ChargePhase::Untracked => {
                    s.charge_state = DhwChargeState::Standby;
                    s.charge_phase = ChargePhase::Idle {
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
    s.charge_state = if b.litres() == s.full_litres {
        DhwChargeState::Full
    } else {
        DhwChargeState::Partial
    };
    s.charge_end = Some(ChargeEnd {
        outlet: r.t1,
        observed: tick,
        age_at_observation,
    });
    apply_standby_decay(s, cfg, tick);
    s.charge_phase = ChargePhase::Idle {
        crossover_achieved: false,
    };
    info!(
        "DHW reference {} (lower {:.1} C, register {:.2} L): {:.1} L at meter time {}",
        r.at,
        r.lower,
        r.volume,
        b.litres(),
        b.sample().time()
    );
}

pub(crate) fn remember_gap_anchor(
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
        s.last_sample.filter(|m| m.fresh_at(now)),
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

pub(crate) async fn persist_dhw_tick(s: &mut DhwState, should_write: bool, pg: &dyn PgAccess) {
    if should_write {
        s.pending_write = !tokio::time::timeout(IO_TIMEOUT, pg.write_dhw(s))
            .await
            .unwrap_or_else(|_| {
                warn!("DHW checkpoint write timed out; will retry");
                false
            });
    }
}

pub(crate) async fn dhw_tracking_loop(
    state: Arc<Mutex<DhwState>>,
    pg: Arc<ReconnectingPg>,
    config: Arc<HubConfig>,
    ebusd_addr: &str,
) {
    let cfg = &config.dhw;

    {
        let (recommended, _) = tokio::time::timeout(
            IO_TIMEOUT,
            pg.query_f64(
                "SELECT recommended_full_litres, time FROM dhw_capacity \
                 WHERE time >= now() - interval '90 days' \
                 ORDER BY time DESC LIMIT 1",
            ),
        )
        .await
        .unwrap_or_default();
        if recommended > 0.0 {
            let mut s = state.lock().await;
            if let Some(new_full) = apply_autoload(
                s.full_litres,
                recommended,
                cfg.full_litres_min,
                cfg.full_litres_max,
            ) {
                let prev = s.full_litres;
                s.full_litres = new_full;
                info!(
                    "DHW autoload: recommended={recommended:.0}L, \
                     config={prev:.0}L → using {:.0}L",
                    s.full_litres
                );
            } else {
                warn!(
                    "DHW autoload: recommended={recommended:.0}L outside sane range \
                     [{:.0}, {:.0}], ignoring",
                    cfg.full_litres_min, cfg.full_litres_max
                );
            }
        }
    }

    let mut first = true;
    let mut recent_charge = None;
    let mut previous_status = ChargeStatus::Unknown;
    let mut next_replay = tokio::time::Instant::now();
    let mut next_charge_history = tokio::time::Instant::now();
    let mut interval = tokio::time::interval(POLL_PERIOD);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        let (sample, charge_status, hwc) = tokio::join!(
            pg.with_timeout(|client| async move { dhw_gap::poll_window(&client).await }),
            tokio::time::timeout(IO_TIMEOUT, read_charge_status(ebusd_addr)),
            tokio::time::timeout(IO_TIMEOUT, get_hwc_storage_temp(ebusd_addr)),
        );
        let (window, meter_problem) = match sample {
            Ok(Ok(rows)) => (rows, None),
            Ok(Err(e)) => {
                warn!("DHW Multical read failed: {e}");
                (Vec::new(), Some("meter query failed"))
            }
            Err(_) => (Vec::new(), Some("meter query timed out")),
        };
        let sample = window.last().copied();
        let charge_status = charge_status.unwrap_or(ChargeStatus::Unknown);
        let hwc = hwc.ok().flatten();

        if first {
            first = false;
            let capacity = state.lock().await.full_litres;
            let range = match (sample, charge_status, hwc) {
                (Some(meter), ChargeStatus::Idle, Some(storage)) => {
                    match pg
                        .with_timeout(|client| async move {
                            dhw_gap::restart_range(&client, meter, Utc::now(), storage, capacity)
                                .await
                        })
                        .await
                    {
                        Ok(Ok(range)) => range,
                        Ok(Err(e)) => {
                            warn!("DHW restart history unavailable: {e}");
                            None
                        }
                        Err(_) => None,
                    }
                }
                _ => None,
            };
            let mut s = state.lock().await;
            s.quantity = range.map(Quantity::Range).unwrap_or(Quantity::Unknown);
            s.pending_write = true;
        }

        let now = Utc::now();
        let mut s = state.lock().await;
        if let Some(reason) = meter_problem {
            invalidate_dhw(&mut s, reason);
        }
        let mut should_write = advance_intermediate_rows(&mut s, cfg, &window);
        should_write |= apply_dhw_sample(&mut s, cfg, sample, now, charge_status, hwc);
        if charge_status == ChargeStatus::Active && previous_status != ChargeStatus::Active {
            recent_charge = Some(now);
        }
        previous_status = charge_status;
        if s.crossover_achieved()
            && s.quantity.litres().is_some()
            && charge_status == ChargeStatus::Idle
        {
            recent_charge = None;
        }
        if let Some(meter) = sample.filter(|m| m.range_fresh_at(now) && m.validated().is_some()) {
            let live_heat_available = charge_status == ChargeStatus::Idle && hwc.is_some();
            if charge_status != ChargeStatus::Active
                && (s.quantity.litres().is_none()
                    || (live_heat_available && recent_charge.is_some()))
                && tokio::time::Instant::now() >= next_replay
            {
                let refresh = if live_heat_available { 60 } else { 30 };
                next_replay = tokio::time::Instant::now() + Duration::from_secs(refresh);
                let capacity = s.full_litres;
                let mut gap_anchor = s.gap_anchor.filter(|_| s.quantity.litres().is_none());
                drop(s);
                let found = pg
                    .with_timeout(|client| async move {
                        dhw_hot::recover(&client, meter, cfg, capacity).await
                    })
                    .await;
                s = state.lock().await;
                match found {
                    Ok(Ok(Some(recovered))) => {
                        s.last_verified_full_at =
                            s.last_verified_full_at.max(Some(recovered.full_at));
                        if recent_charge.is_none_or(|charge| {
                            recovered.full_at >= charge - TimeDelta::seconds(60)
                        }) {
                            let observed_at = Utc::now();
                            if let Some((r, b, age)) = recovered
                                .point
                                .filter(|_| live_heat_available && meter.fresh_at(observed_at))
                                .and_then(|(r, b)| {
                                    Some((r, b, (observed_at - r.at).to_std().ok()?))
                                })
                            {
                                apply_hot_reference(&mut s, r, b, age, Instant::now(), cfg);
                                recent_charge = None;
                                should_write = true;
                            } else {
                                gap_anchor = gap_anchor.or(recovered.register_anchor);
                            }
                        }
                    }
                    Ok(Err(err)) => warn!("DHW hot-history check unavailable: {err}"),
                    Err(_) => warn!("DHW hot-history check timed out"),
                    _ => (),
                }
                if let Some(anchor) = gap_anchor {
                    if s.quantity.litres().is_none() && meter.range_fresh_at(Utc::now()) {
                        drop(s);
                        let gap = pg
                            .with_timeout(|client| async move {
                                dhw_gap::recover_register_gap(
                                    &client,
                                    anchor,
                                    meter,
                                    Utc::now(),
                                    charge_status,
                                    hwc,
                                    cfg,
                                )
                                .await
                            })
                            .await;
                        s = state.lock().await;
                        match gap {
                            Ok(Ok(Some(estimate)))
                                if estimate.fresh_at(
                                    Utc::now(),
                                    charge_status == ChargeStatus::Idle,
                                    hwc.is_some(),
                                ) =>
                            {
                                let recovering = !matches!(s.quantity, Quantity::Gap(_));
                                s.install_gap(estimate);
                                if recovering {
                                    if let Quantity::Gap(gap) = s.quantity {
                                        info!(
                                            "DHW recovered register estimate: {:?}",
                                            gap.litres()
                                        );
                                    }
                                }
                            }
                            Ok(Ok(_)) if matches!(s.quantity, Quantity::Gap(_)) => {
                                s.clear_quantity();
                            }
                            Ok(Err(err)) => warn!("DHW gap history unavailable: {err}"),
                            Err(_) => warn!("DHW gap history timed out"),
                            _ => (),
                        }
                    }
                }
            }
        }
        remember_gap_anchor(&mut s, Utc::now(), charge_status, hwc);
        remember_phone_estimate(&mut s, Utc::now());
        persist_dhw_tick(&mut s, should_write, pg.as_ref()).await;
        drop(s);
        if tokio::time::Instant::now() >= next_charge_history {
            next_charge_history = tokio::time::Instant::now() + Duration::from_secs(60);
            let history = pg
                .with_timeout(|client| async move {
                    last_observed_dhw_heating(&client, Utc::now()).await
                })
                .await;
            match history {
                Ok(Ok(last_seen)) => {
                    let mut s = state.lock().await;
                    s.last_dhw_heating_at = s.last_dhw_heating_at.max(last_seen);
                }
                Ok(Err(err)) => warn!("DHW charge history unavailable: {err}"),
                Err(_) => warn!("DHW charge history timed out"),
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::http::{api_hot_water, test_app_state};
    use crate::pg::{
        dhw_write_row,
        tests::{dead_test_pg, unreachable_pg_config, FakePg},
        DhwCheckpoint,
    };
    use axum::{extract::State, Json};

    pub(crate) fn test_cfg() -> DhwConfig {
        DhwConfig {
            full_litres: 177.0,
            t1_decay_rate: 0.25,
            reduced_t1: 42.0,
            hwc_crash_threshold: 5.0,
            vol_above_hwc: 148.0,
            draw_flow_min: 100.0,
            gap_sharp: 3.5,
            gap_dissolved: 1.5,
            full_litres_min: 160.0,
            full_litres_max: 220.0,
        }
    }

    pub(crate) fn sample(time: DateTime<Utc>, volume: f64, t1: f64) -> MeterSample {
        MeterSample {
            time,
            volume: Some(volume),
            t1: Some(t1),
            flow: Some(0.0),
        }
    }

    fn wt(c: f64) -> WaterTemp {
        WaterTemp::new(c).unwrap()
    }

    impl DhwState {
        pub(crate) fn set_point(&mut self, m: MeterSample, litres: f64) {
            self.quantity = Quantity::Known(Balance::new(m.validated().unwrap(), litres).unwrap());
        }
        pub(crate) fn test_litres(&mut self, litres: f64) {
            let m = self
                .last_sample
                .unwrap_or_else(|| sample(Utc::now(), 1000., 50.).validated().unwrap());
            self.quantity = Quantity::Known(Balance::new(m, litres).unwrap());
        }
    }

    pub(crate) fn test_state() -> DhwState {
        let now = Utc::now();
        let initial = sample(now, 1000., 50.).validated().unwrap();
        DhwState {
            full_litres: 177.0,
            quantity: Quantity::Known(Balance::new(initial, 100.).unwrap()),
            last_known: None,
            last_sample: Some(initial),
            last_heat: None,
            suspended_gap: None,
            gap_anchor: None,
            pending_write: false,
            hot_reference_at: None,
            last_dhw_heating_at: None,
            last_verified_full_at: None,
            multical_timestamp: Some("2026-01-01T00:00:00Z".to_string()),
            charge_end: None,
            effective_t1: 50.0,
            current_t1: WaterTemp::new(50.0),
            current_hwc: WaterTemp::new(48.0),
            charge_phase: ChargePhase::Idle {
                crossover_achieved: false,
            },
            charge_status_unavailable: false,
            charge_state: DhwChargeState::Full,
        }
    }

    #[test]
    fn gap_visibility_tracks_each_live_to_archive_transition() {
        let cfg = test_cfg();
        let from = Utc::now();
        let end = from + TimeDelta::seconds(240);
        let current = sample(end, 1000., 46.);
        let mut s = DhwState::new(220.);
        s.install_gap(dhw_gap::test_gap(
            sample(from, 1000., 46.),
            current,
            from + TimeDelta::seconds(60),
            from + TimeDelta::seconds(100),
            &cfg,
        ));
        for (offset, status, lower, visible) in [
            (0, ChargeStatus::Idle, Some(wt(41.2)), true),
            (1, ChargeStatus::Unknown, Some(wt(41.2)), false),
            (10, ChargeStatus::Idle, None, true),
            (11, ChargeStatus::Idle, None, false),
            (12, ChargeStatus::Idle, Some(wt(41.2)), true),
            (13, ChargeStatus::Active, Some(wt(41.2)), false),
        ] {
            let now = end + TimeDelta::seconds(offset);
            apply_dhw_sample(&mut s, &cfg, Some(current), now, status, lower);
            assert_eq!(
                visible_dhw_range(&s, now).is_some(),
                visible,
                "tick {offset}"
            );
        }
    }

    proptest::proptest! {
        #[test]
        fn refresh_preserves_live_caps_across_draws_and_outages(
            steps in proptest::collection::vec((0u8..4, proptest::bool::ANY, proptest::bool::ANY), 1..12)
        ) {
            let cfg = test_cfg();
            let from = Utc::now();
            let base = sample(from, 1000., 46.);
            let mut now = from + TimeDelta::seconds(20);
            let mut meter = sample(now, 1000., 46.);
            let mut s = DhwState::new(220.);
            s.install_gap(dhw_gap::test_gap(base, meter, now, now, &cfg));
            apply_dhw_sample(&mut s, &cfg, Some(meter), now, ChargeStatus::Idle, Some(wt(40.5)));
            let mut expected = LitresRange {min: 0., max: 148.};
            assert_eq!(visible_dhw_range(&s, now).unwrap().1, expected);
            let mut moved = 0.;
            for (steps, outage, refresh) in steps {
                now += TimeDelta::seconds(10);
                moved += f64::from(steps) * 10.;
                meter = sample(now, 1000. + moved, 46.);
                if outage {
                    apply_dhw_sample(&mut s, &cfg, None, now, ChargeStatus::Unknown, None);
                    assert!(visible_dhw_range(&s, now).is_none());
                }
                apply_dhw_sample(&mut s, &cfg, Some(meter), now, ChargeStatus::Idle, Some(wt(41.2)));
                if outage || refresh || visible_dhw_range(&s, now).is_none() {
                    s.install_gap(dhw_gap::test_gap(base, meter, now, now, &cfg));
                }
                expected.max = (148. - (moved - 10.).max(0.)).max(0.);
                proptest::prop_assert_eq!(visible_dhw_range(&s, now).unwrap().1, expected);
            }
        }
    }

    #[test]
    fn partial_credit_interpolates_but_never_claims_calibrated_full() {
        let cfg = test_cfg();
        for (gap, expected) in [(1., 177.), (1.5, 177.), (2.5, 128.5), (3.5, 80.), (4., 80.)] {
            assert_eq!(partial_charge_litres(80., 220., gap, &cfg), expected);
        }
        assert_eq!(partial_charge_litres(200., 220., 1., &cfg), 200.);
    }

    fn after_hours(s: &mut DhwState, hours: u64) -> Instant {
        let observed = Instant::now();
        s.charge_end = Some(ChargeEnd {
            outlet: wt(50.),
            observed,
            age_at_observation: Duration::ZERO,
        });
        observed + Duration::from_secs(hours * 3600)
    }

    #[test]
    fn recovered_charge_includes_archive_age_before_monotonic_decay() {
        let cfg = test_cfg();
        let mut s = test_state();
        let now = Instant::now();
        let at = Utc::now() - TimeDelta::hours(3);
        let r = dhw_hot::Reference {
            at,
            t1: wt(50.),
            volume: 1000.,
            lower: 46.,
        };
        let b = Balance::new(sample(Utc::now(), 1000., 50.).validated().unwrap(), 177.).unwrap();
        apply_hot_reference(&mut s, r, b, Duration::from_secs(10800), now, &cfg);
        assert_eq!(s.effective_t1, 49.25);
        assert_eq!(s.charge_state, DhwChargeState::Standby);
        apply_standby_decay(&mut s, &cfg, now + Duration::from_secs(3600));
        assert_eq!(s.effective_t1, 49.);
    }

    #[test]
    fn standby_decay_no_charge_end_time_is_noop() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.charge_end = None;
        s.effective_t1 = 50.0;
        s.charge_state = DhwChargeState::Full;

        apply_standby_decay(&mut s, &cfg, Instant::now());

        assert_eq!(s.effective_t1, 50.0);
        assert_eq!(s.charge_state, DhwChargeState::Full);
    }

    #[test]
    fn standby_decay_at_exact_two_hours_marks_standby() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.charge_state = DhwChargeState::Full;

        let now = after_hours(&mut s, 2);
        apply_standby_decay(&mut s, &cfg, now);

        assert_eq!(s.effective_t1, 49.5);
        assert_eq!(s.charge_state, DhwChargeState::Standby);
    }

    #[test]
    fn standby_decay_below_reduced_t1_sets_standby() {
        let cfg = test_cfg();
        let mut s = test_state();
        let now = after_hours(&mut s, 40);
        s.charge_state = DhwChargeState::Full;

        apply_standby_decay(&mut s, &cfg, now);

        assert!(s.effective_t1 < cfg.reduced_t1);
        assert_eq!(s.charge_state, DhwChargeState::Standby);
    }

    #[test]
    fn standby_decay_under_2h_preserves_full_state() {
        let cfg = test_cfg();
        let mut s = test_state();
        let now = after_hours(&mut s, 1);
        s.charge_state = DhwChargeState::Full;

        apply_standby_decay(&mut s, &cfg, now);

        assert!(s.effective_t1 > cfg.reduced_t1);
        assert_eq!(s.charge_state, DhwChargeState::Full);
    }

    #[test]
    fn standby_decay_does_not_override_charging_state_after_two_hours() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.charge_state = DhwChargeState::ChargingBelow;

        let now = after_hours(&mut s, 3);
        apply_standby_decay(&mut s, &cfg, now);

        assert_eq!(s.effective_t1, 49.25);
        assert_eq!(s.charge_state, DhwChargeState::ChargingBelow);
    }

    #[test]
    fn standby_decay_below_reduced_t1_does_not_override_active_charging_state() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.charge_state = DhwChargeState::ChargingUniform;

        let now = after_hours(&mut s, 40);
        apply_standby_decay(&mut s, &cfg, now);

        assert!(s.effective_t1 < cfg.reduced_t1);
        assert_eq!(s.charge_state, DhwChargeState::ChargingUniform);
    }

    #[test]
    fn autoload_applies_max_when_in_sane_range() {
        assert_eq!(apply_autoload(150.0, 177.0, 100.0, 250.0), Some(177.0));
        assert_eq!(apply_autoload(177.0, 150.0, 100.0, 250.0), Some(177.0));
        assert_eq!(apply_autoload(177.0, 177.0, 100.0, 250.0), Some(177.0));
    }

    #[test]
    fn autoload_rejects_outside_sane_bounds() {
        assert_eq!(apply_autoload(177.0, 300.0, 100.0, 250.0), None);
        assert_eq!(apply_autoload(177.0, 50.0, 100.0, 250.0), None);
    }

    #[test]
    fn autoload_accepts_at_exact_boundaries() {
        assert_eq!(apply_autoload(80.0, 100.0, 100.0, 250.0), Some(100.0));
        assert_eq!(apply_autoload(177.0, 250.0, 100.0, 250.0), Some(250.0));
    }

    #[tokio::test]
    async fn small_draw_during_charge_and_bus_dropout_reaches_the_phone_once() {
        let app = test_app_state(dead_test_pg());
        let cfg = test_cfg();
        let start = Utc::now() - TimeDelta::seconds(100);
        let mut s = app.dhw_state.lock().await;
        s.clear_quantity();
        s.full_litres = 220.;
        let tick = |s: &mut DhwState, sec: i64, vol, flow, status, lower: Option<f64>| {
            let time = start + TimeDelta::seconds(sec);
            apply_dhw_sample(
                s,
                &cfg,
                Some(MeterSample {
                    flow: Some(flow),
                    ..sample(time, vol, 46.)
                }),
                time,
                status,
                lower.and_then(WaterTemp::new),
            )
        };
        use ChargeStatus::*;
        tick(&mut s, 0, 1000., 0., Idle, Some(42.));
        tick(&mut s, 10, 1000., 0., Active, Some(42.));
        tick(&mut s, 20, 1000., 0., Active, Some(46.));
        assert!(s.quantity.litres().is_none());
        tick(&mut s, 30, 1000., 360., Active, Some(46.));
        assert!(tick(&mut s, 40, 1000., 360., Idle, Some(46.)));
        assert_eq!(s.quantity.litres(), Some(218.));
        for sec in [50, 60, 70, 80] {
            assert!(tick(&mut s, sec, 1000., 360., Unknown, None));
        }
        assert!(!tick(&mut s, 80, 1000., 360., Unknown, None));
        let DhwCheckpoint::Known(row) = dhw_write_row(&s) else {
            panic!("expected known row");
        };
        assert_eq!(row.hwc_storage, None);
        drop(s);
        let Json(view) = api_hot_water(State(app.clone())).await;
        assert_eq!(view["remaining_litres"], 214.);
        assert_eq!(view["charge_state"], "unknown");
        assert!(view["hwc_storage"].is_null());
        let mut s = app.dhw_state.lock().await;
        assert!(tick(&mut s, 90, 1010., 0., Idle, Some(43.5)));
        let DhwCheckpoint::Known(row) = dhw_write_row(&s) else {
            panic!("expected known row");
        };
        assert_eq!(row.remaining_litres, 214.);
        assert!(!tick(&mut s, 100, 1010., 0., Idle, Some(43.5)));
        drop(s);
        let Json(view) = api_hot_water(State(app)).await;
        assert_eq!(view["remaining_litres"], 214.);
        assert!(view["last_known_estimate"].is_null());
    }

    #[test]
    fn draw_in_a_known_partial_charge_survives_until_idle_completion() {
        let cfg = test_cfg();
        let mut s = test_state();
        let at = Utc::now();
        let m = |sec, flow| MeterSample {
            flow: Some(flow),
            ..sample(at + TimeDelta::seconds(sec), 1000., 46.)
        };
        s.set_point(m(0, 0.), 120.);
        s.last_sample = Some(m(0, 0.).validated().unwrap());
        let tick = |s: &mut DhwState, sec, flow, status| {
            apply_dhw_sample(
                s,
                &cfg,
                Some(m(sec, flow)),
                m(sec, flow).time,
                status,
                Some(wt(44.8)),
            )
        };
        tick(&mut s, 0, 0., ChargeStatus::Idle);
        tick(&mut s, 10, 0., ChargeStatus::Active);
        assert!(tick(&mut s, 20, 360., ChargeStatus::Active));
        assert_eq!(s.quantity.litres(), Some(119.));
        let window = [m(20, 360.), m(30, 360.), m(40, 0.)];
        assert!(advance_intermediate_rows(&mut s, &cfg, &window));
        tick(&mut s, 40, 0., ChargeStatus::Active);
        tick(&mut s, 50, 0., ChargeStatus::Idle);
        assert_eq!(s.quantity.litres(), Some(118.));
    }

    #[test]
    fn missing_heat_never_refills_or_carries_a_point_across_a_long_gap() {
        let mut s = test_state();
        let cfg = test_cfg();
        let start = Utc::now();
        let m = sample(start, 1000., 45.);
        s.set_point(m, 120.);
        s.last_sample = Some(m.validated().unwrap());
        for i in 0..=22 {
            let time = start + TimeDelta::seconds(i * 10);
            let status = match i {
                0 | 4 | 22 => ChargeStatus::Idle,
                1 | 3 => ChargeStatus::Active,
                _ => ChargeStatus::Unknown,
            };
            apply_dhw_sample(
                &mut s,
                &cfg,
                Some(MeterSample { time, ..m }),
                time,
                status,
                Some(wt(45.)),
            );
            if i <= 21 {
                assert_eq!(s.quantity.litres(), Some(120.));
            }
        }
        for i in 23..=42 {
            let time = start + TimeDelta::seconds(i * 10);
            apply_dhw_sample(
                &mut s,
                &cfg,
                Some(MeterSample { time, ..m }),
                time,
                ChargeStatus::Unknown,
                None,
            );
        }
        assert!(s.quantity.litres().is_none());
    }

    #[test]
    fn partial_end_with_meter_step_and_cool_crossover_cannot_invent_a_refill() {
        let cfg = test_cfg();
        for (t1, lower, step) in [(46., 42., 20.), (35., 35., 0.)] {
            let mut s = test_state();
            let at = Utc::now();
            s.set_point(sample(at, 1000., t1), 120.);
            s.last_sample = Some(sample(at, 1000., t1).validated().unwrap());
            for (i, status, vol) in [
                (0, ChargeStatus::Idle, 1000.),
                (1, ChargeStatus::Active, 1000.),
                (2, ChargeStatus::Idle, 1000. + step),
            ] {
                let time = at + TimeDelta::seconds(i * 10);
                apply_dhw_sample(
                    &mut s,
                    &cfg,
                    Some(sample(time, vol, t1)),
                    time,
                    status,
                    Some(wt(lower)),
                );
            }
            assert_eq!(s.quantity.litres(), Some(120. - step));
        }
    }

    #[test]
    fn invalid_or_discontinuous_inputs_never_resume_the_old_point() {
        let cfg = test_cfg();
        let now = Utc::now();
        let fresh = sample(now, 500.0, 45.0);
        let at = |seconds| now + TimeDelta::seconds(seconds);
        let idle = ChargeStatus::Idle;
        let full = Some(wt(45.0));
        for (sample, now, storage) in [
            (None, at(10), full),
            (
                Some(MeterSample {
                    volume: None,
                    ..fresh
                }),
                at(10),
                full,
            ),
            (
                Some(MeterSample {
                    t1: Some(0.0),
                    ..fresh
                }),
                at(10),
                full,
            ),
            (
                Some(MeterSample {
                    flow: None,
                    ..fresh
                }),
                at(10),
                full,
            ),
            (Some(fresh), at(26), full),
            (Some(self::sample(at(30), 510.0, 45.0)), at(30), full),
            (Some(self::sample(at(10), 0.0, 45.0)), at(10), full),
            (Some(self::sample(at(-1), 510.0, 45.0)), at(10), full),
        ] {
            let mut s = test_state();
            s.set_point(fresh, 100.);
            s.last_sample = Some(fresh.validated().unwrap());
            assert!(apply_dhw_sample(&mut s, &cfg, sample, now, idle, storage));
            assert!(matches!(s.quantity, Quantity::Unknown));
            s.pending_write = false;
            let recovery = self::sample(at(40), 520.0, 45.0);
            assert!(!apply_dhw_sample(
                &mut s,
                &cfg,
                Some(recovery),
                at(40),
                idle,
                full
            ));
            assert!(matches!(s.quantity, Quantity::Unknown));
        }
    }

    #[tokio::test]
    async fn failed_invalidation_is_retried_even_without_telemetry() {
        let mut s = test_state();
        let should_write = apply_dhw_sample(
            &mut s,
            &test_cfg(),
            None,
            Utc::now(),
            ChargeStatus::Unknown,
            None,
        );
        persist_dhw_tick(
            &mut s,
            should_write,
            &ReconnectingPg::new(unreachable_pg_config()),
        )
        .await;
        assert!(s.pending_write && matches!(s.quantity, Quantity::Unknown));
        let should_write = apply_dhw_sample(
            &mut s,
            &test_cfg(),
            None,
            Utc::now(),
            ChargeStatus::Unknown,
            None,
        );
        assert!(should_write);
        persist_dhw_tick(&mut s, should_write, &FakePg::default()).await;
        assert!(!s.pending_write);
        assert!(!apply_dhw_sample(
            &mut s,
            &test_cfg(),
            None,
            Utc::now(),
            ChargeStatus::Unknown,
            None
        ));
    }

    mod prop {
        use super::*;
        use proptest::prelude::*;

        fn arb_cfg() -> impl Strategy<Value = DhwConfig> {
            (
                100.0..300.0_f64,
                0.1..1.0_f64,
                35.0..45.0_f64,
                2.0..10.0_f64,
                50.0..200.0_f64,
                50.0..200.0_f64,
            )
                .prop_flat_map(|(full, decay, reduced, crash, vol, flow)| {
                    (0.5..5.0_f64).prop_flat_map(move |gap_d| {
                        ((gap_d + 0.1)..10.0_f64).prop_map(move |gap_s| DhwConfig {
                            full_litres: full,
                            t1_decay_rate: decay,
                            reduced_t1: reduced,
                            hwc_crash_threshold: crash,
                            vol_above_hwc: vol,
                            draw_flow_min: flow,
                            gap_sharp: gap_s,
                            gap_dissolved: gap_d,
                            full_litres_min: 160.0,
                            full_litres_max: 220.0,
                        })
                    })
                })
        }

        proptest! {
            #[test]
            fn no_crossover_remaining_bounded(
                cfg in arb_cfg(),
                prior_remaining in 0.0..300.0_f64,
                t1 in 30.0..60.0_f64,
                hwc in 20.0..60.0_f64,
            ) {
                let after = partial_charge_litres(prior_remaining.min(cfg.full_litres),cfg.full_litres,t1-hwc,&cfg);
                prop_assert!((0.0..=cfg.full_litres).contains(&after));
            }

            #[test]
            fn no_crossover_monotonic_in_gap(
                cfg in arb_cfg(),
                prior_remaining in 0.0..300.0_f64,
                t1_base in 35.0..55.0_f64,
                hwc_hi in 30.0..50.0_f64,
            ) {
                let hwc_lo = hwc_hi - 2.0;
                if hwc_lo < 0.0 || hwc_hi >= t1_base {
                    return Ok(());
                }

                let prior=prior_remaining.min(cfg.full_litres);
                prop_assert!(partial_charge_litres(prior,cfg.full_litres,t1_base-hwc_hi,&cfg)
                    >= partial_charge_litres(prior,cfg.full_litres,t1_base-hwc_lo,&cfg));
            }

            #[test]
            fn autoload_never_decreases_current(
                current in 50.0..300.0_f64,
                recommended in 50.0..300.0_f64,
                min in 50.0..150.0_f64,
                max_offset in 50.0..200.0_f64,
            ) {
                let max = min + max_offset;
                if let Some(result) = apply_autoload(current, recommended, min, max) {
                    prop_assert!(result >= current,
                        "autoload {} < current {}", result, current);
                }
            }

            #[test]
            fn standby_decay_t1_never_increases(
                cfg in arb_cfg(),
                t1_end in 40.0..55.0_f64,
                steps in proptest::collection::vec((1u64..3600, -9i64..=9), 2..20),
            ) {
                let mut s = test_state();
                let mut tick = Instant::now();
                let mut wall = Utc::now();
                s.set_point(sample(wall, 1000., t1_end), 100.);
                s.last_sample = Some(sample(wall, 1000., t1_end).validated().unwrap());
                s.effective_t1 = t1_end;
                s.charge_end = Some(ChargeEnd { outlet: wt(t1_end), observed: tick, age_at_observation: Duration::ZERO });
                let mut elapsed = 0;
                for (seconds, skew) in steps {
                    let prior = s.effective_t1;
                    elapsed += seconds;
                    tick += Duration::from_secs(seconds);
                    wall += TimeDelta::seconds(10);
                    let m = sample(wall, 1000., t1_end);
                    apply_dhw_sample_at(&mut s, &cfg, Some(m), wall + TimeDelta::seconds(9 + skew), tick, ChargeStatus::Idle, Some(wt(45.)));
                    prop_assert!(s.effective_t1 <= prior);
                    prop_assert_eq!(s.effective_t1, t1_end - cfg.t1_decay_rate * (elapsed as f64 / 3600.));
                }
            }

            #[test]
            fn measured_draw_cannot_raise_a_balance(prior in 0.0..220.0, flow in 0.0..1500.0, step in 0.0..20.0) {
                let m = sample(Utc::now(), 1000., 46.);
                let mut b = Balance::new(m.validated().unwrap(), prior).unwrap();
                let next = MeterSample {
                    time: m.time + TimeDelta::seconds(10),
                    volume: Some(1000. + step),
                    flow: Some(flow),
                    ..m
                };
                prop_assert!(b.advance(next, Some(wt(45.)), &test_cfg()));
                prop_assert!((0.0..=prior).contains(&b.litres()));
            }
        }
    }
}
