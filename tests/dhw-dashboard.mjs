import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import vm from 'node:vm';

const embedded = readFileSync(new URL('../src/dashboard.html', import.meta.url), 'utf8');
const sectionOrder = [
  'id="dhw-card"', 'id="lights"', 'id="shower-litres"', 'id="comfort-title">Room comfort</h2>',
  'id="draws"', 'id="heating-action"',
].map(marker => embedded.indexOf(marker));
assert(sectionOrder.every((offset, i) => offset >= 0 && (i === 0 || offset > sectionOrder[i - 1])));
const dashboard = embedded.split("const waterKey = ")[1].split('function buildLights()')[0];
const clock = Date.parse('2026-11-30T08:00:00Z');
const nodes = new Map(['estimate-status', 'litres', 'hw-at', 'last-heating']
  .map(id => [id, { textContent: id === 'estimate-status' ? 'No estimate yet' : '', hidden: false, hasAttribute: () => false }]));
let cached;
let now = clock;
const fixture = {
  ok: true,
  remaining_litres: null,
  full_litres: 220,
  timestamp: '2026-11-30T08:00:00Z',
  last_recorded_estimate: { litres: 219.6, recorded_at: '2026-11-30T00:28:00Z' },
  last_dhw_heating_at: '2026-11-29T23:42:06Z',
  last_verified_full_at: '2026-11-29T23:38:55Z',
};
let fetch = async () => ({ ok: true, json: async () => fixture });
class Clock extends Date { static now() { return now; } }
function loadDashboard() {
  return vm.createContext({
    Date: Clock,
    document: { getElementById: id => nodes.get(id) },
    localStorage: { getItem: () => cached, setItem: (_, value) => { cached = value; } },
    fetch: (...args) => fetch(...args),
  });
}
function page() {
  const context = loadDashboard();
  vm.runInContext('const waterKey = ' + dashboard, context);
  return expression => vm.runInContext(expression, context);
}
const text = id => nodes.get(id).textContent;
let evaluate = page();
assert.equal(text('estimate-status'), 'No estimate yet');
assert.equal(nodes.get('estimate-status').hidden, false);
assert.equal(nodes.get('litres').hidden, true);

function shows(expected, timestamp) {
  assert.equal(nodes.get('estimate-status').hidden, true);
  assert.equal(nodes.get('litres').hidden, false);
  assert.equal(text('litres'), expected);
  assert.equal(nodes.get('hw-at').dateTime, new Date(timestamp).toISOString());
  const date = new Date(timestamp);
  assert.equal(text('hw-at'), 'Updated ' + new Intl.DateTimeFormat('en-GB', {
    timeZone: 'Europe/London', hour: '2-digit', minute: '2-digit', hourCycle: 'h23',
  }).format(date) + ' ' + new Intl.DateTimeFormat('en-GB', {
    timeZone: 'Europe/London', day: '2-digit', month: '2-digit', year: '2-digit',
  }).format(date));
}

await evaluate('updateHotWater()');
shows('220 L', fixture.last_recorded_estimate.recorded_at);
assert.equal(text('last-heating'), '8 hours ago');
assert.equal(nodes.get('last-heating').dateTime, new Date(fixture.last_dhw_heating_at).toISOString());

now = clock + 35000;
for (const [reading, expected] of [
  [{ remaining_litres_range: { min: 150, max: 170 } }, '150–170 L'],
  [{ remaining_litres_range: { min: 0, max: 148 } }, 'Up to 148 L'],
  [{ remaining_litres: 0 }, '0 L'],
]) {
  fetch = async () => ({ ok: true, json: async () => ({ ...fixture, ...reading }) });
  await evaluate('updateHotWater()');
  shows(expected, fixture.timestamp);
  assert.equal(text('hw-at'), 'Updated 08:00 30/11/26');
}

now += 30 * 60000;
evaluate('renderHotWater()');
shows('0 L', fixture.timestamp);
assert.equal(text('hw-at'), 'Updated 08:00 30/11/26');
for (const [elapsed, age] of [[0, '1 min ago'], [59, '1 min ago'], [60, '1 min ago'], [3599, '59 min ago'], [3600, '1 hour ago'], [86400, '1 day ago'], [172800, '2 days ago']]) {
  assert.equal(evaluate('displayAge(Date.now() - ' + (elapsed * 1000) + ')'), age);
}
evaluate = page();
shows('0 L', fixture.timestamp);
fetch = async () => { throw Error('offline'); };
await evaluate('updateHotWater()');
shows('0 L', fixture.timestamp);
fetch = async () => ({ ok: false });
await evaluate('updateHotWater()');
shows('0 L', fixture.timestamp);
fetch = async () => ({ ok: true, json: async () => fixture });
await evaluate('updateHotWater()');
shows('0 L', fixture.timestamp);

const latest = '2026-11-30T08:26:00Z';
fetch = async () => ({ ok: true, json: async () => ({
  ...fixture, last_known_estimate: { range: { min: 0, max: 99 }, sample_at: latest },
}) });
await evaluate('updateHotWater()');
shows('Up to 99 L', latest);

let completeOld;
fetch = () => new Promise(resolve => { completeOld = resolve; });
const oldPoll = evaluate('updateHotWater()');
fetch = async () => ({ ok: true, json: async () => fixture });
await evaluate('updateHotWater()');
completeOld({ ok: true, json: async () => ({ ...fixture, remaining_litres: 220 }) });
await oldPoll;
shows('Up to 99 L', latest);

const update = '2026-11-30T08:30:00Z';
fetch = async () => ({ ok: true, json: async () => ({
  ...fixture, remaining_litres: 95, timestamp: update,
}) });
await evaluate('updateHotWater()');
shows('95 L', update);

console.log('DHW dashboard: dated range and zero, offline and stale continuity, reload, and monotonic updates passed');

const tankCode = embedded.slice(
  embedded.indexOf('const formatWaterTemp ='),
  embedded.indexOf('const drawLitres ='),
);
for (const id of ['tank-top', 'tank-top-at', 'tank-bottom', 'tank-bottom-at', 'circuit-temps', 'boost-btn']) {
  nodes.set(id, { textContent: '—', hidden: true, hasAttribute: attr => attr === 'data-tank-time' && id.endsWith('-at') });
}
const tank = loadDashboard();
vm.runInContext('const waterKey = ' + dashboard + tankCode, tank);
const probe = name => vm.runInContext(`updateTankProbe('${name}')`, tank);
const circuit = () => vm.runInContext('updateDhwStatus()', tank);
const json = value => ({ok: true, json: async () => value});
const topAt = '2026-11-30T08:30:00Z';
const bottomAt = '2026-11-30T08:29:45Z';
let finishCircuit;
let finishBottom;
fetch = url => {
  if (url === '/api/dhw/circuit') return new Promise(resolve => { finishCircuit = resolve; });
  if (url === '/api/dhw/tank/bottom') return new Promise(resolve => { finishBottom = resolve; });
  assert.equal(url, '/api/dhw/tank/top');
  return Promise.resolve(json({celsius: 45.34, sample_at: topAt}));
};
const busyCircuit = circuit();
const busyBottom = probe('bottom');
await probe('top');
assert.equal(text('tank-top'), '45°C');
assert.equal(nodes.get('tank-top-at').dateTime, new Date(topAt).toISOString());
assert.equal(text('tank-bottom'), '—');
finishBottom(json({celsius: 34.5, sample_at: bottomAt}));
await busyBottom;
assert.equal(text('tank-bottom'), '35°C');
assert.equal(nodes.get('tank-top-at').hidden, true);
assert.equal(nodes.get('tank-bottom-at').hidden, true);
assert.equal(nodes.get('tank-bottom-at').dateTime, new Date(bottomAt).toISOString());
finishCircuit(json({ok: true, charging: true, dhw_circuit_active: true, flow_temp: 52, return_temp: 43.5}));
await busyCircuit;
assert.equal(text('circuit-temps'), 'DHW circuit · Flow 52.0°C · Return 43.5°C');
assert.equal(nodes.get('circuit-temps').hidden, false);
fetch = async url => {
  if (url === '/api/dhw/circuit') throw Error('bus timeout');
  if (url === '/api/dhw/tank/top') return json({celsius: 10, sample_at: bottomAt}); // older
  return json(null);
};
await Promise.all([probe('top'), probe('bottom'), circuit()]);
assert.equal(text('tank-top'), '45°C');
assert.equal(text('tank-bottom'), '35°C');
assert.equal(nodes.get('circuit-temps').hidden, true);
now = Date.parse(topAt) + 105000;
vm.runInContext("for (const probe of ['top','bottom']) renderDhwAge(document.getElementById('tank-' + probe + '-at'))", tank);
assert.equal(nodes.get('tank-top-at').hidden, true);
assert.equal(nodes.get('tank-bottom-at').hidden, false);
assert.equal(text('tank-bottom-at'), '2 min ago');
console.log('DHW dashboard: both tank probes update independently of the circuit and retain their original timestamps');

const drawAndHeatCode = embedded.slice(
  embedded.indexOf('const drawLitres ='),
  embedded.indexOf("const comfort = id =>"),
);
function testNode() {
  return {
    textContent: '', dataset: {}, children: [],
    replaceChildren(...children) { this.children = children; },
    append(...children) { this.children.push(...children); },
    addEventListener() {}, removeAttribute() {},
  };
}
for (const id of ['heating-action', 'heating-result', 'shower-time', 'shower-litres', 'draw-note', 'draws']) {
  nodes.set(id, testNode());
}
const drawContext = loadDashboard();
drawContext.document.createElement = testNode;
drawContext.confirm = () => { throw Error('unexpected start confirmation'); };
let handbackMarker;
Object.assign(drawContext.localStorage, {
  getItem: key => key === 'heating.unconfirmedHandback.v1' ? handbackMarker : cached,
  setItem: (key, value) => { if (key === 'heating.unconfirmedHandback.v1') handbackMarker = value; },
  removeItem: () => { handbackMarker = undefined; },
});
vm.runInContext('const waterKey = ' + dashboard + drawAndHeatCode, drawContext);
const run = source => vm.runInContext(source, drawContext);
const shower = {started_at: '2026-07-02T06:48:00Z', litres: 48.72, likely_shower: true};
fetch = async () => json({
  ok: true, heat_at: '2026-07-02T03:48:00Z', last_likely_shower: shower, observed_litres: 49.12,
  history_incomplete: true, draws: [{started_at: '2026-07-02T05:48:00Z', litres: .4}, shower],
});
await run('updateDraws()');
assert.equal(text('shower-litres'), '~49 L');
assert.equal(text('shower-time'), '07:48 · 2 Jul');
assert.equal(nodes.get('draws').children[0].children.map(n => n.textContent ?? n).join(''), '07:48 · ~49 L · Likely shower');
assert.equal(nodes.get('draws').children[1].children.map(n => n.textContent ?? n).join(''), '06:48 · <1 L');
assert.match(text('draw-note'), /History incomplete/);
fetch = async () => { throw Error('offline'); };
await run('updateDraws()');
assert.equal(nodes.get('draws').children.length, 2);
assert.equal(text('shower-litres'), '~49 L');

const baseline = {mode: 'disabled', handback_pending: false, ledger_close_pending: false};
const action = nodes.get('heating-action');
const receipt = {
  ...baseline, ok: true, action: 'handed_back',
  verified: ['Hc1HeatCurve=0.55 (verified, written)', 'Hc1MinFlowTempDesired=20 (verified)', 'Z1OpMode=auto (verified, unchanged)'],
};
const calls = [];
let handback;
let controller = {...baseline, mode: 'heating_trial', write_scope: 'heating_only'};
fetch = async (url, options) => {
  calls.push([options?.method || 'GET', url]);
  if (url === '/api/heating/status') return json(controller);
  assert.equal(url, '/api/heating/action/handback');
  controller = baseline;
  return json(handback);
};
await run('updateHeating()');
assert.equal(action.dataset.state, 'on');
assert.equal(action.textContent, 'Return to Vaillant control');
for (handback of [
  {ok: true},
  {...receipt, ok: false, error: 'physical hand-back unverified'},
  {...receipt, action: 'activated'},
  {...receipt, handback_pending: true},
  {...receipt, ledger_close_pending: true},
  {...receipt, verified: receipt.verified.slice(0, 2)},
]) {
  calls.length = 0;
  await run('heatingAction("handback")');
  assert.equal(handbackMarker, '1');
  assert.match(text('heating-result'), /Action unconfirmed/);
  assert.equal(action.textContent, 'Return to Vaillant control');
  await run('heatingAction("start-trial")');
  assert.deepEqual(calls, [['POST', '/api/heating/action/handback'], ['GET', '/api/heating/status']]);
}
handback = receipt;
await run('heatingAction("handback")');
assert.equal(text('heating-result'), 'Hand-back verified.');
assert.equal(action.dataset.state, 'off');
assert.equal(action.textContent, 'Start adaptive period');
assert.equal(handbackMarker, undefined);

// Rendering a passive status and declining the start confirmation must never actuate.
drawContext.confirm = () => false;
calls.length = 0;
await run('updateHeating()');
await run('heatingAction("start-trial")');
assert.deepEqual(calls, [['GET', '/api/heating/status']]);
console.log('DHW dashboard: London summer time, newest-first draws, stale history and guarded heating hand-back passed');
