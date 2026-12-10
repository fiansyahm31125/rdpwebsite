export function reconcileTabOrder(order, sessions) {
  const validIds = new Set();
  const sessionIds = [];
  for (const session of sessions || []) {
    if (session?.id && !validIds.has(session.id)) {
      validIds.add(session.id);
      sessionIds.push(session.id);
    }
  }

  const next = [];
  const seen = new Set();
  for (const id of order || []) {
    if (validIds.has(id) && !seen.has(id)) {
      seen.add(id);
      next.push(id);
    }
  }
  for (const id of sessionIds) {
    if (!seen.has(id)) {
      seen.add(id);
      next.push(id);
    }
  }
  return next;
}

export function orderSessions(sessions, order) {
  const byId = new Map();
  for (const session of sessions || []) {
    if (session?.id) byId.set(session.id, session);
  }
  return reconcileTabOrder(order, sessions)
    .map(id => byId.get(id))
    .filter(Boolean);
}

export function reorderTabIds(order, fromIndex, toIndex) {
  if (!Array.isArray(order) || order.length < 2) return order;
  const maxIndex = order.length - 1;
  const from = Math.max(0, Math.min(maxIndex, Math.trunc(fromIndex)));
  const to = Math.max(0, Math.min(maxIndex, Math.trunc(toIndex)));
  if (!Number.isFinite(from) || !Number.isFinite(to) || from === to) return order;

  const next = order.slice();
  const [moved] = next.splice(from, 1);
  next.splice(to, 0, moved);
  return next;
}

export function nextSelectedAfterClose(orderedIds, closedId, currentSelected) {
  if (currentSelected !== closedId) return currentSelected;
  const index = orderedIds.indexOf(closedId);
  const remaining = orderedIds.filter(id => id !== closedId);
  if (remaining.length === 0) return null;
  if (index === -1) return remaining.at(-1) ?? null;
  return remaining[Math.min(index, remaining.length - 1)] ?? null;
}

export function clampTabDragOffset(rects, fromIndex, rawDx) {
  if (!Array.isArray(rects) || rects.length === 0) return 0;
  const dragged = rects[fromIndex];
  if (!dragged) return 0;
  const minDx = rects[0].left - dragged.left;
  const maxDx = rects[rects.length - 1].right - dragged.right;
  return Math.max(minDx, Math.min(maxDx, rawDx));
}

export function computeTabDropIndex(rects, fromIndex, dx) {
  if (!Array.isArray(rects) || rects.length < 2) return fromIndex;
  const dragged = rects[fromIndex];
  if (!dragged) return fromIndex;

  let target = fromIndex;
  if (dx > 0) {
    const draggedRight = dragged.right + dx;
    for (let i = fromIndex + 1; i < rects.length; i += 1) {
      if (draggedRight > rects[i].center) {
        target = i;
      }
    }
  } else if (dx < 0) {
    const draggedLeft = dragged.left + dx;
    for (let i = fromIndex - 1; i >= 0; i -= 1) {
      if (draggedLeft < rects[i].center) {
        target = i;
      }
    }
  }
  return target;
}

export function computeTabTranslateX(index, dragState) {
  if (!dragState) return 0;
  const { fromIndex, targetIndex, dx, width } = dragState;
  if (index === fromIndex) return dx;
  if (fromIndex < targetIndex && index > fromIndex && index <= targetIndex) {
    return -width;
  }
  if (fromIndex > targetIndex && index >= targetIndex && index < fromIndex) {
    return width;
  }
  return 0;
}
