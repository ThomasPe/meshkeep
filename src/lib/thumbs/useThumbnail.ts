// Resolves a thumbnail key to an object URL, with a small LRU so scrolling back and forth
// does not re-fetch. Bytes come through the backend (raw IPC), never via a file:// URL.
import { useEffect, useState } from 'react';
import { getBackend } from '@/lib/backend';

const MAX = 1500;
const cache = new Map<string, string>(); // key -> object URL, insertion order = LRU
const inflight = new Map<string, Promise<string>>();
/** Counts `forgetThumbnail` per key: a read that began before the last one holds the old picture. */
const generation = new Map<string, number>();

function remember(key: string, url: string) {
  cache.delete(key);
  cache.set(key, url);
  while (cache.size > MAX) {
    const [oldKey, oldUrl] = cache.entries().next().value as [string, string];
    cache.delete(oldKey);
    URL.revokeObjectURL(oldUrl);
  }
}

export function loadThumbnail(key: string): Promise<string> {
  const hit = cache.get(key);
  if (hit) { remember(key, hit); return Promise.resolve(hit); }
  let p = inflight.get(key);
  if (!p) {
    const began = generation.get(key) ?? 0;
    const read: Promise<string> = getBackend()
      .then((b) => b.readThumbnail(key))
      .then((bytes) => {
        const url = URL.createObjectURL(new Blob([bytes], { type: 'image/png' }));
        // forgotten while this was read: it is the picture from before, and must not become
        // the cached one again
        if ((generation.get(key) ?? 0) === began) remember(key, url);
        return url;
      })
      .finally(() => { if (inflight.get(key) === read) inflight.delete(key); });
    inflight.set(key, read);
    p = read;
  }
  return p;
}

/** `null` while loading or when there is no key; the URL once the PNG is in memory. `rev`
 * changes when a new picture was stored under a key that is already on screen. */
export function useThumbnail(key: string | null | undefined, rev = 0): string | null {
  const [url, setUrl] = useState<string | null>(() => (key ? cache.get(key) ?? null : null));
  useEffect(() => {
    if (!key) { setUrl(null); return; }
    const hit = cache.get(key);
    if (hit) { setUrl(hit); return; }
    let alive = true;
    loadThumbnail(key).then((u) => { if (alive) setUrl(u); }).catch(() => { if (alive) setUrl(null); });
    return () => { alive = false; };
  }, [key, rev]);
  return url;
}

/** Forgets one key, so a re-rendered PNG under the same key is fetched again. */
export function forgetThumbnail(key: string) {
  // a read under way would bring the old picture back: the next load starts its own
  generation.set(key, (generation.get(key) ?? 0) + 1);
  inflight.delete(key);
  const url = cache.get(key);
  if (url) { cache.delete(key); URL.revokeObjectURL(url); }
}

/** Test seam / cache clearing. */
export function dropThumbnailCache() {
  for (const url of cache.values()) URL.revokeObjectURL(url);
  cache.clear();
}
