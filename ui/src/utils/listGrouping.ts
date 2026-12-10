export interface PlannedPrefixGroup<T> {
  prefix: string;
  items: T[];
}

export interface FolderBucket<T> {
  name: string;
  items: T[];
}

const utf8Encoder = new TextEncoder();

/**
 * Mirrors backend `pd_storage::config_store::normalize_folder_path`:
 * converts `\` -> `/`, trims segments, drops empty / `.` / `..`,
 * caps at 10 segments and 240 UTF-8 bytes, and trims trailing `/`.
 */
export function normalizeGroupPath(raw?: string | null): string {
  const parts: string[] = [];
  for (const seg of (raw ?? '').replace(/\\/g, '/').split('/')) {
    const t = seg.trim();
    if (!t || t === '.' || t === '..') continue;
    parts.push(t);
    if (parts.length >= 10) break;
  }
  let joined = parts.join('/');
  if (utf8Encoder.encode(joined).length > 240) {
    let bytes = 0;
    let end = 0;
    for (const ch of joined) {
      const b = utf8Encoder.encode(ch).length;
      if (bytes + b > 240) break;
      bytes += b;
      end += ch.length;
    }
    joined = joined.slice(0, end).replace(/\/+$/g, '');
  }
  return joined;
}

/**
 * Multi-token case-insensitive AND search (`"ps10 30k ранний"` matches
 * `"PS10 TOP | 20–25 / ≤1 | 30k | ранний отбор"` even out of order).
 */
export function matchesMultiTokenSearch(haystack: string, query: string): boolean {
  const q = query.trim().toLowerCase();
  if (!q) return true;
  const hay = haystack.toLowerCase();
  const tokens = q.split(/\s+/).filter(Boolean);
  return tokens.every((tok) => hay.includes(tok));
}

/**
 * Groups items by their normalized prefix before `|` (e.g. `PS10 TOP | ...` -> `PS10 TOP`).
 * Only creates groups when at least `minGroupSize` items share the same prefix and
 * at least one matching item is ungrouped or in a different group.
 */
export function computePrefixGroups<T extends { name: string; folder?: string }>(
  items: T[],
  minGroupSize = 2
): PlannedPrefixGroup<T>[] {
  const buckets = new Map<string, T[]>();
  for (const item of items) {
    const idx = item.name.indexOf('|');
    if (idx <= 0) continue;
    const prefix = normalizeGroupPath(item.name.slice(0, idx));
    if (!prefix) continue;
    const list = buckets.get(prefix);
    if (list) list.push(item);
    else buckets.set(prefix, [item]);
  }
  const planned: PlannedPrefixGroup<T>[] = [];
  for (const [prefix, list] of buckets.entries()) {
    if (list.length < minGroupSize) continue;
    const needsMove = list.some((it) => normalizeGroupPath(it.folder) !== prefix);
    if (needsMove) {
      planned.push({ prefix, items: list });
    }
  }
  planned.sort((a, b) => b.items.length - a.items.length || a.prefix.localeCompare(b.prefix));
  return planned;
}

export function collectAllGroupNames<T extends { folder?: string }>(
  items: T[],
  declaredFolders: string[] = []
): string[] {
  const seen = new Set<string>();
  const add = (raw?: string | null) => {
    const norm = normalizeGroupPath(raw);
    if (!norm) return;
    seen.add(norm);
  };
  for (const f of declaredFolders) add(f);
  for (const it of items) add(it.folder);
  return [...seen].sort((a, b) => a.localeCompare(b));
}

export function groupItemsByFolder<T extends { folder?: string }>(
  filteredItems: T[],
  allGroupNames: string[],
  includeEmptyDeclared: boolean
): {
  folders: FolderBucket<T>[];
  ungrouped: T[];
} {
  const buckets = new Map<string, FolderBucket<T>>();
  if (includeEmptyDeclared) {
    for (const f of allGroupNames) {
      if (!buckets.has(f)) buckets.set(f, { name: f, items: [] });
    }
  }
  const ungrouped: T[] = [];
  for (const item of filteredItems) {
    const norm = normalizeGroupPath(item.folder);
    if (!norm) {
      ungrouped.push(item);
      continue;
    }
    let b = buckets.get(norm);
    if (!b) {
      b = { name: norm, items: [] };
      buckets.set(norm, b);
    }
    b.items.push(item);
  }
  const folders = [...buckets.values()].sort((a, b) => a.name.localeCompare(b.name));
  return { folders, ungrouped };
}
