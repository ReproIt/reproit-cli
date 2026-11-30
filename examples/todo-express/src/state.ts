// Per-user undo history of archived todo IDs. It lives in memory on purpose:
// the reference scenario is single-process and needs no persistence.
export const undoLists = new Map<number, number[]>();

export function pushUndo(userId: number, todoId: number): void {
  const list = undoLists.get(userId) ?? [];
  list.push(todoId);
  undoLists.set(userId, list);
}
