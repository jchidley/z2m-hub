use super::*;
use crate::config::HubConfig;
use crate::dhw_types::{IO_TIMEOUT, POLL_PERIOD};
use crate::ebus::{get_hwc_storage_temp, read_charge_status};
use crate::pg::{last_observed_dhw_heating, PgAccess, ReconnectingPg};
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::warn;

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
                 WHERE time BETWEEN now() - interval '90 days' AND now() \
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

    let mut live_lower = std::collections::VecDeque::new();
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
        while live_lower
            .front()
            .is_some_and(|&(at, _)| at < now - dhw_gap::GAP_LOOKBACK)
        {
            live_lower.pop_front();
        }
        let mut s = state.lock().await;
        if let Some(reason) = meter_problem {
            invalidate_dhw(&mut s, reason);
        }
        let mut should_write = advance_intermediate_rows(&mut s, cfg, &window);
        should_write |=
            apply_dhw_sample_at(&mut s, cfg, sample, now, Instant::now(), charge_status, hwc);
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
                        let previous_lower = live_lower.make_contiguous();
                        let gap = pg
                            .with_timeout(|client| async move {
                                dhw_gap::recover_register_gap(
                                    &client,
                                    anchor,
                                    meter,
                                    now,
                                    (charge_status, hwc),
                                    previous_lower,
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
        if charge_status == ChargeStatus::Active {
            live_lower.clear();
        } else if let Some(temp) = hwc {
            live_lower.push_back((now, temp));
        }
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
