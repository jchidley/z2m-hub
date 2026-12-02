use std::time::Duration;
use tokio::time::Instant;
use tracing::info;

pub(super) const MOTION_LIGHTS: [&str; 2] = ["landing", "hall"];
const MOTION_SENSORS: [&str; 2] = ["landing_motion", "hall_motion"];
const DARK_LUX: f64 = 35.0;
pub(super) const OFF_DELAY: Duration = Duration::from_secs(300);
pub(super) const REPORT_GRACE: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Power {
    On,
    Off,
}

impl Power {
    pub(super) fn from_payload(payload: &serde_json::Value) -> Option<Self> {
        match payload.get("state")?.as_str()? {
            "ON" => Some(Self::On),
            "OFF" => Some(Self::Off),
            _ => None,
        }
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::On => "ON",
            Self::Off => "OFF",
        }
    }
}

#[derive(Clone, Copy)]
struct TimedPower {
    power: Power,
    until: Instant,
}

struct CommandReport {
    expected: TimedPower,
    retry_on: bool,
}

#[derive(Default)]
struct Relay {
    observed: Option<Power>,
    managed: Option<Power>,
    manual: Option<TimedPower>,
    command: Option<CommandReport>,
}

#[derive(Default)]
pub(super) struct AutomationState {
    motion_until: Option<Instant>,
    illuminance: [Option<f64>; MOTION_SENSORS.len()],
    relays: [Relay; MOTION_LIGHTS.len()],
}

type Emit<'a> = dyn FnMut(&str, Power) -> bool + 'a;

impl AutomationState {
    pub(super) fn begin_connection(&mut self) {
        for relay in &mut self.relays {
            relay.observed = None;
            relay.command = None;
        }
    }

    fn motion_active(&self, now: Instant) -> bool {
        self.motion_until.is_some_and(|until| now < until)
    }

    pub(super) fn motion_report(
        &mut self,
        topic: &str,
        payload: &serde_json::Value,
        now: Instant,
        emit: &mut Emit<'_>,
    ) {
        let Some(sensor) = MOTION_SENSORS.iter().position(|&name| name == topic) else {
            return;
        };
        let active = self.motion_active(now);
        let sample_lux = payload
            .get("illuminance")
            .and_then(|v| v.as_f64())
            .filter(|lux| *lux >= 0.0);
        if !active
            && !self
                .relays
                .iter()
                .any(|r| r.observed == Some(Power::On) || r.managed == Some(Power::On))
        {
            if let Some(lux) = sample_lux {
                self.illuminance[sensor] = Some(lux);
            }
        }
        let decision_lux = sample_lux
            .filter(|lux| *lux <= DARK_LUX)
            .or(self.illuminance[sensor]);
        let motion = payload.get("occupancy").and_then(|v| v.as_bool()) == Some(true);
        let keep_on = motion && (active || decision_lux.is_some_and(|lux| lux <= DARK_LUX));
        if keep_on {
            self.motion_until = Some(now + OFF_DELAY);
            if active {
                info!(sensor = topic, "Motion lighting timer extended");
            } else {
                info!(
                    sensor = topic,
                    ?decision_lux,
                    threshold_lux = DARK_LUX,
                    "Motion lighting started"
                );
            }
        } else if motion {
            info!(
                sensor = topic,
                ?decision_lux,
                ?sample_lux,
                threshold_lux = DARK_LUX,
                "Motion lighting skipped"
            );
        }
        self.reconcile(now, keep_on, emit);
    }

    pub(super) fn dashboard(
        &mut self,
        light: &str,
        power: Power,
        now: Instant,
        emit: &mut Emit<'_>,
    ) {
        if !emit(light, power) {
            return;
        }
        if let Some(i) = MOTION_LIGHTS.iter().position(|&name| name == light) {
            let motion_active = self.motion_active(now);
            info!(
                light,
                power = power.name(),
                motion_active,
                source = "dashboard",
                "Manual lighting override"
            );
            let relay = &mut self.relays[i];
            relay.note_manual(power, now);
            relay.expect(power, now, false);
        }
    }

    pub(super) fn relay_report(
        &mut self,
        i: usize,
        power: Power,
        now: Instant,
        emit: &mut Emit<'_>,
    ) -> bool {
        let active = self.motion_active(now);
        let light = MOTION_LIGHTS[i];
        let relay = &mut self.relays[i];
        if let Some(command) = &mut relay.command {
            if power != command.expected.power && now < command.expected.until {
                if active && command.retry_on {
                    command.retry_on = false;
                    info!(light, "Retrying ON after early OFF report");
                    emit(light, Power::On);
                }
                return false;
            }
        }
        if relay.observed.is_some_and(|prior| prior != power)
            && !relay
                .command
                .as_ref()
                .is_some_and(|cmd| cmd.expected.power == power)
        {
            info!(
                light,
                power = power.name(),
                motion_active = active,
                source = "unmatched_relay_change",
                "Manual lighting override"
            );
            relay.note_manual(power, now);
        }
        relay.observed = Some(power);
        true
    }

    pub(super) fn tick(&mut self, now: Instant, emit: &mut Emit<'_>) {
        self.reconcile(now, false, emit);
    }

    fn reconcile(&mut self, now: Instant, motion_report: bool, emit: &mut Emit<'_>) {
        let active = self.motion_active(now);
        if !active && self.motion_until.take().is_some() {
            info!("Motion lighting timer expired");
        }
        for (&light, relay) in MOTION_LIGHTS.iter().zip(&mut self.relays) {
            relay.manual = relay.manual.filter(|m| now < m.until);
            let goal = relay
                .manual
                .map(|m| m.power)
                .or(active.then_some(Power::On));
            let send = match (relay.managed, goal) {
                (previous, Some(power)) if previous != Some(power) => Some(power),
                (Some(Power::On), None) => Some(Power::Off),
                (Some(Power::On), Some(Power::On))
                    if motion_report
                        && relay.manual.is_none()
                        && relay.observed == Some(Power::Off)
                        && relay
                            .command
                            .as_ref()
                            .is_none_or(|cmd| now >= cmd.expected.until) =>
                {
                    Some(Power::On)
                }
                _ => None,
            };
            relay.managed = goal;
            if let Some(power) = send {
                relay.command = None;
                if emit(light, power) {
                    relay.expect(power, now, power == Power::On);
                }
            }
        }
    }
}

impl Relay {
    fn note_manual(&mut self, power: Power, now: Instant) {
        self.manual = Some(TimedPower {
            power,
            until: now + OFF_DELAY,
        });
        self.managed = Some(power);
        self.command = None;
    }

    fn expect(&mut self, power: Power, now: Instant, retry_on: bool) {
        self.command = Some(CommandReport {
            expected: TimedPower {
                power,
                until: now + REPORT_GRACE,
            },
            retry_on,
        });
    }
}
