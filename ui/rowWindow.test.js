import test from 'node:test';
import assert from 'node:assert/strict';
import { DB_ROW_HEIGHT, columnWidths, visibleRowRange } from './rowWindow.js';

test('visible range always covers the viewport and stays in bounds', () => {
  for (const rows of [0, 1, 7, 1000]) {
    for (let top = 0; top <= rows * DB_ROW_HEIGHT; top += 13) {
      const { start, end } = visibleRowRange(top, 300, rows);
      assert.ok(start >= 0 && end <= rows && start <= end);
      assert.ok(start * DB_ROW_HEIGHT <= top);
      assert.ok(end === rows || end * DB_ROW_HEIGHT >= top + 300);
      assert.ok(end - start <= 50);
    }
  }
});

test('column widths follow the longest value and are capped', () => {
  const [short, long, header] = columnWidths(['a', 'b', 'customer_identifier'], [[1, 'x'.repeat(500), null]], v => String(v));
  assert.ok(short < 60);
  assert.equal(long, 340);
  assert.ok(header > 140);
});
