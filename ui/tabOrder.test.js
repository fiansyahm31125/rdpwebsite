import test from 'node:test';
import assert from 'node:assert/strict';
import {
  clampTabDragOffset,
  computeTabDropIndex,
  computeTabTranslateX,
  nextSelectedAfterClose,
  orderSessions,
  reconcileTabOrder,
  reorderTabIds,
} from './tabOrder.js';

test('reconcileTabOrder preserves custom order, strips closed tabs, and appends new sessions', () => {
  const sessions = [{ id: 'a' }, { id: 'b' }, { id: 'c' }, { id: 'd' }];
  assert.deepEqual(
    reconcileTabOrder(['c', 'ghost', 'a', 'c'], sessions),
    ['c', 'a', 'b', 'd'],
  );
  assert.deepEqual(
    orderSessions(sessions, ['d', 'b']).map(s => s.id),
    ['d', 'b', 'a', 'c'],
  );
});

test('reorderTabIds moves items cleanly and returns same reference on no-op', () => {
  const initial = ['a', 'b', 'c', 'd'];
  assert.equal(reorderTabIds(initial, 1, 1), initial);
  assert.deepEqual(reorderTabIds(initial, 0, 2), ['b', 'c', 'a', 'd']);
  assert.deepEqual(reorderTabIds(initial, 3, 0), ['d', 'a', 'b', 'c']);
  assert.deepEqual(reorderTabIds(initial, 1, 99), ['a', 'c', 'd', 'b']);
  assert.deepEqual(reorderTabIds(initial, 2, -5), ['c', 'a', 'b', 'd']);
});

test('nextSelectedAfterClose selects adjacent tab in visual order', () => {
  const visual = ['video', 'promosi', 'undangan'];
  assert.equal(nextSelectedAfterClose(visual, 'promosi', 'video'), 'video');
  assert.equal(nextSelectedAfterClose(visual, 'promosi', 'promosi'), 'undangan');
  assert.equal(nextSelectedAfterClose(visual, 'undangan', 'undangan'), 'promosi');
  assert.equal(nextSelectedAfterClose(visual, 'video', 'video'), 'promosi');
  assert.equal(nextSelectedAfterClose(['solo'], 'solo', 'solo'), null);
});

test('computeTabDropIndex handles asymmetric tab widths cleanly without dead zones', () => {
  const rects = [
    { left: 0, right: 100, width: 100, center: 50 },
    { left: 100, right: 340, width: 240, center: 220 },
    { left: 340, right: 440, width: 100, center: 390 },
  ];

  // Narrow tab 0 dragged right across wide tab 1 and narrow tab 2
  assert.equal(computeTabDropIndex(rects, 0, 0), 0);
  assert.equal(computeTabDropIndex(rects, 0, 119), 0);
  assert.equal(computeTabDropIndex(rects, 0, 121), 1);
  assert.equal(computeTabDropIndex(rects, 0, 291), 2);

  // Wide tab 1 dragged left across narrow tab 0 (clamped at -100)
  assert.equal(clampTabDragOffset(rects, 1, -200), -100);
  assert.equal(clampTabDragOffset(rects, 1, 200), 100);
  assert.equal(computeTabDropIndex(rects, 1, -49), 1);
  assert.equal(computeTabDropIndex(rects, 1, -51), 0);
  assert.equal(computeTabDropIndex(rects, 1, -100), 0);

  // Wide tab 1 dragged right across narrow tab 2
  assert.equal(computeTabDropIndex(rects, 1, 49), 1);
  assert.equal(computeTabDropIndex(rects, 1, 51), 2);
});

test('computeTabTranslateX shifts only displaced tabs by dragged tab width', () => {
  const dragRight = { fromIndex: 0, targetIndex: 2, dx: 260, width: 120 };
  assert.equal(computeTabTranslateX(0, dragRight), 260);
  assert.equal(computeTabTranslateX(1, dragRight), -120);
  assert.equal(computeTabTranslateX(2, dragRight), -120);
  assert.equal(computeTabTranslateX(3, dragRight), 0);

  const dragLeft = { fromIndex: 2, targetIndex: 0, dx: -240, width: 150 };
  assert.equal(computeTabTranslateX(0, dragLeft), 150);
  assert.equal(computeTabTranslateX(1, dragLeft), 150);
  assert.equal(computeTabTranslateX(2, dragLeft), -240);
  assert.equal(computeTabTranslateX(3, dragLeft), 0);

  assert.equal(computeTabTranslateX(1, null), 0);
});
