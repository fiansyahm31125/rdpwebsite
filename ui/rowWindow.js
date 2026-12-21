// Windowing math for long tables (DB result grid, file lists). Rows must have a uniform height.
// DB_ROW_HEIGHT must match .db-grid-table td in style.css.
export const DB_ROW_HEIGHT = 29;
const OVERSCAN = 10;
const STEP = 10;

export function visibleRowRange(scrollTop, viewportHeight, rowCount, rowHeight = DB_ROW_HEIGHT) {
  const first = Math.floor(Math.max(0, scrollTop) / rowHeight);
  const count = Math.ceil(Math.max(0, viewportHeight) / rowHeight);
  // Snap to steps so small scrolls keep the same range and do not re-render.
  const start = Math.max(0, Math.min(Math.floor(first / STEP) * STEP - OVERSCAN, rowCount));
  const end = Math.min(rowCount, Math.ceil((first + count) / STEP) * STEP + OVERSCAN);
  return { start, end: Math.max(start, end) };
}

// Widths come from all rows up front: with only visible rows in the DOM, automatic table layout
// would make columns jump while scrolling.
export function columnWidths(columns, rows, format) {
  return columns.map((name, index) => {
    let chars = 4;
    for (const row of rows) {
      const length = format(row[index]).length;
      if (length > chars) chars = length;
      if (chars >= 45) break;
    }
    return Math.round(Math.min(340, Math.max(chars * 7.3, String(name).length * 7.6) + 20));
  });
}
