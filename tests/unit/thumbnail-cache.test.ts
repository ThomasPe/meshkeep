import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

// The picture of a project is cached by its key, and the key stays when the source file
// changes: the new picture is stored under the key the old one is cached under (#124).
const reads: Array<{ key: string; answer: (bytes: number) => void }> = [];
vi.mock('@/lib/backend', () => ({
  getBackend: async () => ({
    readThumbnail: (key: string) => new Promise<ArrayBuffer>((res) => reads.push({ key, answer: (bytes) => res(new ArrayBuffer(bytes)) })),
  }),
}));

import { dropThumbnailCache, forgetThumbnail, loadThumbnail } from '@/lib/thumbs/useThumbnail';

const settle = () => new Promise((r) => setTimeout(r, 0));

describe('thumbnail cache', () => {
  beforeEach(() => {
    reads.length = 0;
    // the URL says how many bytes its picture has: 1 is the old picture, 2 the new one
    vi.spyOn(URL, 'createObjectURL').mockImplementation((b) => `blob:${(b as Blob).size}`);
    vi.spyOn(URL, 'revokeObjectURL').mockImplementation(() => undefined);
  });
  afterEach(() => { dropThumbnailCache(); vi.restoreAllMocks(); });

  it('reads a key once and answers from memory after that', async () => {
    const first = loadThumbnail('a');
    const second = loadThumbnail('a');
    await settle();
    expect(reads).toHaveLength(1);
    reads[0]!.answer(1);
    expect(await first).toBe('blob:1');
    expect(await second).toBe('blob:1');
    expect(await loadThumbnail('a')).toBe('blob:1');
    expect(reads).toHaveLength(1);
  });

  it('a read of the old picture that is still under way does not come back as the new one', async () => {
    // a card scrolls into view and asks for the picture
    const old = loadThumbnail('k');
    await settle();
    // the queue stores a new picture under the same key
    forgetThumbnail('k');
    const fresh = loadThumbnail('k');
    await settle();
    expect(reads, 'the load after the store reads again').toHaveLength(2);
    reads[1]!.answer(2);
    expect(await fresh).toBe('blob:2');
    // the old read answers last
    reads[0]!.answer(1);
    await old;
    expect(await loadThumbnail('k'), 'and does not replace what is cached').toBe('blob:2');
    expect(reads).toHaveLength(2);
  });

  it('an old read that answers first is not cached either', async () => {
    const old = loadThumbnail('k');
    await settle();
    forgetThumbnail('k');
    reads[0]!.answer(1);
    await old;
    const fresh = loadThumbnail('k');
    await settle();
    expect(reads).toHaveLength(2);
    reads[1]!.answer(2);
    expect(await fresh).toBe('blob:2');
  });
});
