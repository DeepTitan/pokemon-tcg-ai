import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { createElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { BackgroundSettings } from '../BackgroundSettings.js';
import { pollTrackerEnvironment } from '../environment-polling.js';
import { captureIndicator, visibleCaptureError, recordingNotice } from '../capture-status-model.js';
import type { TrackerEnvironment } from '../types.js';

function environment(overrides: Partial<TrackerEnvironment['capture']> = {}, clientRunning = true): TrackerEnvironment {
  return {
    clientInstalled: clientRunning,
    clientRunning,
    pid: clientRunning ? 42 : null,
    captureMode: 'existing-client',
    capture: {
      permissionReady: true,
      enabled: true,
      observerRunning: true,
      routeActive: true,
      clientAttached: false,
      waitingForMatchEnd: false,
      matchInProgress: false,
      frameCount: 0,
      operationCount: 0,
      lastError: null,
      observerPort: 8899,
      ...overrides,
    },
  };
}

assert.deepEqual(captureIndicator(environment({ enabled: false })), { label: 'Paused', tone: 'paused' });
assert.deepEqual(captureIndicator(environment({}, false)), { label: 'Ready', tone: 'ready' });
assert.deepEqual(captureIndicator(environment({ routeActive: false }, false)), { label: 'Connecting', tone: 'connecting' });
assert.deepEqual(captureIndicator(environment({ observerRunning: false }, false)), { label: 'Connecting', tone: 'connecting' });
assert.deepEqual(captureIndicator(environment({ waitingForMatchEnd: true, matchInProgress: true, lastError: 'stale route warning' })), { label: 'Waiting', tone: 'waiting' });
assert.equal(visibleCaptureError(environment({ waitingForMatchEnd: true, matchInProgress: true, lastError: 'stale route warning' })), null);
assert.deepEqual(captureIndicator(environment()), { label: 'Connecting', tone: 'connecting' });
assert.deepEqual(captureIndicator(environment({ clientAttached: true })), { label: 'Live', tone: 'live' });
assert.deepEqual(captureIndicator(environment({ lastError: 'route failed' })), { label: 'Attention', tone: 'error' });
const healthyCaptureWithAuxiliaryFailure = environment({
  clientAttached: true,
  lastError: 'TCG Live rejected the local capture certificate: received fatal alert: CertificateUnknown',
});
assert.deepEqual(captureIndicator(healthyCaptureWithAuxiliaryFailure), { label: 'Live', tone: 'live' });
assert.equal(visibleCaptureError(healthyCaptureWithAuxiliaryFailure), null);
assert.equal(visibleCaptureError(environment({ lastError: 'route failed' })), 'route failed');

const firstInstall = environment({ permissionReady: false, enabled: false, lastError: 'Trace needs its one-time local capture permission first.' }, false);
assert.equal(visibleCaptureError(firstInstall), null);
assert.equal(recordingNotice(firstInstall, false, firstInstall.capture.lastError, null), null);
assert.equal(recordingNotice(environment(), true, 'Resource temporarily unavailable (os error 35)', null), null);
assert.equal(recordingNotice(environment(), false, 'Resource temporarily unavailable (os error 35)', null), 'Recording needs attention. Open Settings for recovery steps.');
assert.match(recordingNotice(environment(), false, null, 'TCG Live rejected the local capture certificate: CertificateUnknown')!, /TCG Live couldn’t connect to the recorder/);
const directPlayNotice = 'TCG Live rejected Trace’s recording certificate. Between matches, choose Pause recording in Trace, quit Live, then quit Trace. Reopen only Live to play without recording.';
assert.equal(recordingNotice(environment(), false, null, directPlayNotice), directPlayNotice);
const settingsHelp = (lastError: string) => renderToStaticMarkup(createElement(BackgroundSettings, {
  environment: environment({ lastError }), onCapture: () => {},
}));
const certificateHelp = settingsHelp(directPlayNotice);
assert.ok(certificateHelp.includes(directPlayNotice));
assert.doesNotMatch(certificateHelp, /quit and reopen Trace|Connection details/);
const routeHelp = settingsHelp('Route unavailable');
assert.match(routeHelp, /quit and reopen Trace/);
assert.match(routeHelp, /Connection details.*Route unavailable/);
assert.equal(visibleCaptureError(environment({ enabled: false, lastError: directPlayNotice })), null);
assert.equal(visibleCaptureError(environment({ clientAttached: true, lastError: directPlayNotice })), null);
assert.equal(recordingNotice(environment(), false, null, 'TCG Live’s TLS handshake with Trace failed: connection reset'), 'Recording needs attention. Open Settings for recovery steps.');
const lostRecording = environment({ lastError: 'Recording fell behind. Part of this game may be missing. Game traffic is still being forwarded.' });
assert.deepEqual(captureIndicator(lostRecording), { label: 'Attention', tone: 'error' });
assert.match(recordingNotice(lostRecording, false, null, visibleCaptureError(lostRecording))!, /Part of this game may be missing\. Finish your game before restarting Trace/);
assert.equal(recordingNotice(environment(), false, null, null), null, 'recovery removes the recording notice');
assert.match(recordingNotice(environment(), false, 'Sign-in registration failed', null)!, /automatic startup/);

const trackerAppSource = readFileSync(new URL('../TrackerApp.tsx', import.meta.url), 'utf8');
assert.match(trackerAppSource, /className="capture-safety-backdrop"/);
assert.match(trackerAppSource, /role="alertdialog" aria-modal="true"/);
assert.match(trackerAppSource, /Trace can’t safely tell whether a match is active\./);
assert.match(trackerAppSource, /leave Trace open until it says Ready/);
assert.match(trackerAppSource, /if \(environment\.capture\.waitingForMatchEnd\) setPlaying\(false\)/);
assert.doesNotMatch(trackerAppSource, /capture-safety-banner/);

const updateNoticeSource = readFileSync(new URL('../UpdateNotice.tsx', import.meta.url), 'utf8');
assert.match(updateNoticeSource, /if \(matchInProgressRef\.current \|\| \(await getTrackerEnvironment\(\)\)\.clientRunning\) \{/);
assert.match(updateNoticeSource, /disabled=\{busy \|\| checking \|\| repairing \|\| matchInProgress\}/);

console.log('capture-status-model: healthy recordings, modal waiting state, and update deferral verified');

// Capture startup and operation storage must stay independent of paid account checks.
assert.doesNotMatch(trackerAppSource, /membershipSessionReady|membershipBlocked/);
const backgroundSource = readFileSync(new URL('../../../src-tauri/src/background.rs', import.meta.url), 'utf8');
const automaticCapture = backgroundSource.match(/if state\.should_record\(\) && permission_ready \{[\s\S]*?drop\(_operation\);/)?.[0];
const manualCapture = trackerAppSource.match(/const changeTracking = useCallback\([\s\S]*?\}, \[[^\]]+\]\);/)?.[0];
assert.ok(automaticCapture, 'automatic capture startup remains covered');
assert.ok(manualCapture, 'manual capture toggle remains covered');
for (const capturePath of [automaticCapture, manualCapture]) {
  assert.doesNotMatch(capturePath, /membership|traceAccess|fullHistory|showStudyUpgrade/);
}
assert.match(automaticCapture, /crate::capture::start\(app.clone\(\)\)/);
assert.match(manualCapture, /startTracking\(\)/);
const recorderSource = readFileSync(new URL('../../../src-tauri/src/capture.rs', import.meta.url), 'utf8');
assert.doesNotMatch(recorderSource, /admit_match|require_trace/);
// Opponent privacy redaction must never gate native recording or own inventory.
const projectionMarker = '// Full starting inventories stay in native storage.';
assert.ok(recorderSource.includes(projectionMarker));
assert.doesNotMatch(recorderSource.slice(0, recorderSource.indexOf(projectionMarker)), /crate::membership|has_full_history/);
assert.match(recorderSource, /project_operation\(operation\)/);

// A leftover native socket must not advertise capture for a closed client or
// an observer/route that has stopped receiving the current game's traffic.
assert.deepEqual(captureIndicator(environment({ clientAttached: true }, false)), { label: 'Ready', tone: 'ready' });
for (const failed of [{ observerRunning: false }, { routeActive: false }]) {
  const stale = environment({ ...failed, clientAttached: true, lastError: 'Capture unavailable' });
  assert.deepEqual(captureIndicator(stale), { label: 'Attention', tone: 'error' });
  assert.equal(visibleCaptureError(stale), 'Capture unavailable');
}


test('status checks wait for completion and discard superseded results', async context => {
  context.mock.timers.enable({ apis: ['setTimeout'] });
  const clock = context.mock.timers;
  const pending: Array<{ resolve: (value: TrackerEnvironment) => void; reject: () => void }> = [];
  const received: TrackerEnvironment[] = [];
  const polling = pollTrackerEnvironment(() => new Promise((resolve, reject) => {
    pending.push({ resolve, reject });
  }), status => received.push(status));
  const snapshot = environment();

  clock.tick(0);
  clock.tick(30_000);
  assert.equal(pending.length, 1, 'a slow native check cannot accumulate more calls');
  polling.invalidate(); // Settings returned a newer capture state.
  pending[0].resolve(snapshot);
  await Promise.resolve();
  assert.equal(received.length, 0);
  clock.tick(3000);
  pending[1].reject();
  await Promise.resolve();
  clock.tick(3000);
  pending[2].resolve(snapshot);
  await Promise.resolve();
  assert.deepEqual(received, [snapshot], 'polling recovers after a transient failure');

  clock.tick(3000);
  polling.stop();
  pending[3].resolve(snapshot);
  await Promise.resolve();
  clock.tick(30_000);
  assert.equal(received.length, 1, 'an unmounted component receives no late response');
  assert.equal(pending.length, 4, 'cleanup prevents further native calls');
});
