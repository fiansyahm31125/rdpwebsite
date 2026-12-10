import test from 'node:test';
import assert from 'node:assert/strict';
import {
  RDP_RESOLUTIONS,
  VNC_RESOLUTIONS,
  computeRdpTargetResolution,
  computeVncTargetResolution,
  computeZoomedSize,
} from './zoom.js';

test('Auto Penuh (HD) scales up small boxes proportionally without letterboxing', () => {
  const result = computeRdpTargetResolution('auto', 565, 455, 1);
  assert.deepEqual(result, { width: 1280, height: 1030, scaleFactor: 100 });
  assert.equal(result.width % 2, 0);
  assert.equal(result.height % 2, 0);
  assert.ok(Math.abs(result.width / result.height - 565 / 455) < 0.01);
});

test('Auto Penuh (Full HD) scales up small boxes proportionally with min 1920x1080', () => {
  const result = computeRdpTargetResolution('auto-fhd', 565, 455, 1);
  assert.deepEqual(result, { width: 1920, height: 1546, scaleFactor: 100 });
  assert.ok(Math.abs(result.width / result.height - 565 / 455) < 0.01);
});

test('Ikuti Kotak uses raw viewport dimensions and HiDPI scale', () => {
  assert.deepEqual(
    computeRdpTargetResolution('exact', 565, 455, 1),
    { width: 564, height: 454, scaleFactor: 100 },
  );
});

test('Auto Penuh preserves native HiDPI when viewport already meets HD threshold', () => {
  assert.deepEqual(
    computeRdpTargetResolution('auto', 1600, 900, 1.5),
    { width: 2400, height: 1350, scaleFactor: 150 },
  );
});

test('Fixed preset ignores small viewport and uses 100% scaleFactor', () => {
  assert.deepEqual(
    computeRdpTargetResolution('1920x1080', 565, 455, 1.5),
    { width: 1920, height: 1080, scaleFactor: 100 },
  );
});

test('Extreme narrow box clamps proportionally within 4K bounds and keeps even dimensions', () => {
  const result = computeRdpTargetResolution('auto', 250, 600, 1);
  assert.deepEqual(result, { width: 900, height: 2160, scaleFactor: 100 });
  assert.equal(result.width % 2, 0);
  assert.equal(result.height % 2, 0);
  assert.ok(Math.abs(result.width / result.height - 250 / 600) < 0.01);
});

test('computeZoomedSize fits 1280x1030 into 565x455 box at 100% zoom with full coverage', () => {
  assert.deepEqual(
    computeZoomedSize({
      viewportWidth: 565,
      viewportHeight: 455,
      contentWidth: 1280,
      contentHeight: 1030,
      scaleMode: 'fit',
      zoom: 100,
    }),
    { width: 565, height: 455 },
  );
});

test('RDP and VNC presets expose low-spec resolutions 1024x768 and 800x600', () => {
  for (const preset of ['1024x768', '800x600']) {
    assert.ok(RDP_RESOLUTIONS.some(item => item.value === preset), `Missing RDP preset ${preset}`);
    assert.ok(VNC_RESOLUTIONS.some(item => item.value === preset), `Missing VNC preset ${preset}`);
  }
});

test('liteMode caps RDP desktop resolution and disables HiDPI scaling on wide screens', () => {
  const result = computeRdpTargetResolution('auto', 1440, 900, 2, true);
  assert.equal(result.scaleFactor, 100);
  assert.ok(result.width <= 1024 && result.height <= 768);
  assert.equal(result.width % 2, 0);
  assert.equal(result.height % 2, 0);
  assert.ok(Math.abs(result.width / result.height - 1440 / 900) < 0.02);
});

test('liteMode caps RDP desktop resolution to 800x600 bounds on narrow phones', () => {
  const result = computeRdpTargetResolution('auto', 390, 700, 3, true);
  assert.equal(result.scaleFactor, 100);
  assert.ok(result.width <= 800 && result.height <= 600);
  assert.equal(result.width % 2, 0);
  assert.equal(result.height % 2, 0);
  assert.ok(Math.abs(result.width / result.height - 390 / 700) < 0.02);
});

test('liteMode caps VNC resolution cleanly for desktop and narrow phones', () => {
  const wide = computeVncTargetResolution('auto', 1440, 900, true);
  assert.ok(wide.width <= 1024 && wide.height <= 768);
  assert.equal(wide.width % 2, 0);
  assert.equal(wide.height % 2, 0);

  const narrow = computeVncTargetResolution('auto', 390, 700, true);
  assert.ok(narrow.width <= 800 && narrow.height <= 600);
  assert.equal(narrow.width % 2, 0);
  assert.equal(narrow.height % 2, 0);
});
