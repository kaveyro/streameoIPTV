/// localStorage key of the scope picked last.
export const GUIDE_SCOPE = "guideScope";

/// Which channels the TV guide lists: all, the favorites, one of the favorites
/// lists ("list:3") or the category the guide was opened with. In its own file
/// so the home page can use it without pulling in the (lazy loaded) guide.
export type GuideScope = "all" | "favorites" | "group" | `list:${number}`;

export function listScope(listId: number): GuideScope {
  return `list:${listId}`;
}

/** The favorites list of a "list:3" scope. */
export function scopeListId(scope?: GuideScope): number | undefined {
  return scope?.startsWith("list:") ? Number(scope.slice("list:".length)) : undefined;
}

/** The scope picked last in the guide; all channels without one. */
export function storedGuideScope(): GuideScope {
  try {
    const stored = localStorage.getItem(GUIDE_SCOPE);
    if (stored === "favorites" || /^list:\d+$/.test(stored ?? "")) return stored as GuideScope;
  } catch {
    // Only a convenience, see storeGuideScope.
  }
  return "all";
}

/** Remembers the pick. Not a category: it only exists while one is open. */
export function storeGuideScope(scope: GuideScope) {
  if (scope === "group") return;
  try {
    localStorage.setItem(GUIDE_SCOPE, scope);
  } catch (e) {
    // The guide opens with all channels next time.
    console.error(e);
  }
}
