import { strToU8 } from 'fflate';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { parseModel } from '@/lib/mesh';
import { generate3mf, generateObj, generateStl } from '@/lib/mesh/generate';
import { parseObj } from '@/lib/mesh/obj';
import { parse3mf, parseModelXml } from '@/lib/mesh/threemf';
import { ALIVE_MS, collectMesh, parseViaWorker, streamModel, WORKER_BOOT_MS, WORKER_SILENCE_MS, type MeshWorkerMessage } from '@/lib/mesh/stream';
import { computeFlatNormals, MeshError, type ParsedMesh } from '@/lib/mesh/types';

const bounds = (p: Float32Array) => {
  const min = [Infinity, Infinity, Infinity], max = [-Infinity, -Infinity, -Infinity];
  for (let i = 0; i < p.length; i += 3) for (let k = 0; k < 3; k++) { min[k] = Math.min(min[k]!, p[i + k]!); max[k] = Math.max(max[k]!, p[i + k]!); }
  return { min, max };
};

describe('OBJ', () => {
  it('parses triangles, quads (fan), negative indices and vertex normals', () => {
    const text = ['v 0 0 0', 'v 1 0 0', 'v 1 1 0', 'v 0 1 0', 'vn 0 0 1', 'f 1//1 2//1 3//1 4//1', 'f -4 -3 -2', '# comment', 'usemtl ignored'].join('\n');
    const m = parseObj(new TextEncoder().encode(text).buffer as ArrayBuffer);
    expect(m.triangles).toBe(3);
    expect(m.positions.length).toBe(27);
    expect(Array.from(m.normals.slice(0, 3))).toEqual([0, 0, 1]);
    // the second face has no normal index -> zero normal is kept per-vertex (renderer tolerates it)
    expect(Array.from(m.positions.slice(18, 21))).toEqual([0, 0, 0]);
  });
  it('counts a negative index back from the line it stands on, not from the end of the file', () => {
    const text = [
      'v 0 0 0', 'v 1 0 0', 'v 0 1 0', 'vn 0 0 1', 'f -3//-1 -2//-1 -1//-1',
      'v 5 0 0', 'v 6 0 0', 'v 5 1 0', 'vn 1 0 0', 'f -3//-1 -2//-1 -1//-1',
    ].join('\n');
    const m = parseObj(new TextEncoder().encode(text).buffer as ArrayBuffer);
    expect(Array.from(m.positions)).toEqual([0, 0, 0, 1, 0, 0, 0, 1, 0, 5, 0, 0, 6, 0, 0, 5, 1, 0]);
    expect(Array.from(m.normals.slice(0, 3))).toEqual([0, 0, 1]);
    expect(Array.from(m.normals.slice(9, 12))).toEqual([1, 0, 0]);
  });
  it('takes positive indices that point ahead, and leaves what the file does not hold at zero', () => {
    const at = (...lines: string[]) => Array.from(parseObj(new TextEncoder().encode(lines.join('\n')).buffer as ArrayBuffer).positions);
    expect(at('f 1 2 3', 'v 1 0 0', 'v 2 0 0', 'v 3 1 0')).toEqual([1, 0, 0, 2, 0, 0, 3, 1, 0]);
    // 0 is no index, -9 lies before the first vertex, 7 behind the last
    expect(at('v 1 1 1', 'v 2 2 2', 'f 0 -9 7')).toEqual([0, 0, 0, 0, 0, 0, 0, 0, 0]);
  });
  it('computes flat normals when the file has none', () => {
    const m = parseObj(new TextEncoder().encode('v 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3\n').buffer as ArrayBuffer);
    expect(Array.from(m.normals.slice(0, 3))).toEqual([0, 0, 1]);
  });
  it('rejects files without faces', () => {
    expect(() => parseObj(new TextEncoder().encode('v 0 0 0\n').buffer as ArrayBuffer)).toThrow(/no faces/);
  });
  it('round-trips the generated surface', () => {
    const m = parseObj(generateObj(400, 1));
    expect(m.triangles).toBeGreaterThanOrEqual(400);
    expect(m.normals.length).toBe(m.positions.length);
  });
});

describe('3MF', () => {
  it('parses objects, components and build transforms', () => {
    const m = parse3mf(generate3mf());
    // cube (12) + object 2 = two component instances of the cube (24) -> 36 triangles
    expect(m.triangles).toBe(36);
    const { min, max } = bounds(m.positions);
    expect(min).toEqual([0, 0, 0]);
    // second item: cube at x+30 (component) lifted by z+25 (build item) -> max x 50, z 45
    expect(max[0]).toBe(50);
    expect(max[2]).toBe(45);
  });
  it('falls back to all objects when there is no build section', () => {
    const { objects, build } = parseModelXml('<model><resources><object id="7"><mesh><vertices><vertex x="0" y="0" z="0"/><vertex x="1" y="0" z="0"/><vertex x="0" y="1" z="0"/></vertices><triangles><triangle v1="0" v2="1" v3="2"/></triangles></mesh></object></resources></model>');
    expect(objects.get('7')?.mesh?.t.length).toBe(3);
    expect(build).toEqual([]);
  });
  it('finds the model part through _rels and ignores unrelated entries', () => {
    const buf = generate3mf({ 'Metadata/Slic3r_PE.config': strToU8('; prusa'), 'Metadata/thumbnail.png': new Uint8Array([137, 80, 78, 71]) });
    expect(parse3mf(buf).triangles).toBe(36);
  });
  it('reports archives without geometry', () => {
    expect(() => parse3mf(generate3mf({ '3D/3dmodel.model': strToU8('<model></model>') }))).toThrow(/no mesh geometry/);
  });
});

describe('parseModel', () => {
  it('dispatches by extension and rejects unknown formats', () => {
    expect(parseModel(generateStl(100), 'STL').triangles).toBeGreaterThanOrEqual(100);
    expect(parseModel(generateObj(100), 'obj').triangles).toBeGreaterThanOrEqual(100);
    expect(parseModel(generate3mf(), '3mf').triangles).toBe(36);
    expect(() => parseModel(new ArrayBuffer(8), 'step')).toThrow(/no parser/);
  });
  it('flat normals are unit length', () => {
    const n = computeFlatNormals(Float32Array.from([0, 0, 0, 2, 0, 0, 0, 2, 0]));
    expect(Math.hypot(n[0]!, n[1]!, n[2]!)).toBeCloseTo(1);
  });
});

describe('STL format detection (#142)', () => {
  // Binary exporters may write "solid" into the 80-byte header; size alone decides.
  const withSolidHeader = (buffer: ArrayBuffer) => {
    const copy = buffer.slice(0);
    new Uint8Array(copy).set(new TextEncoder().encode('solid exported part'));
    return copy;
  };

  it('keeps every triangle when bytes follow the last binary triangle', () => {
    const exact = withSolidHeader(generateStl(100, 3));
    const padded = new Uint8Array(exact.byteLength + 3);
    padded.set(new Uint8Array(exact));
    expect(parseModel(padded.buffer as ArrayBuffer, 'stl').triangles).toBe(parseModel(exact, 'stl').triangles);
  });

  it('reads the complete triangles of a truncated binary file instead of an empty mesh', () => {
    const exact = withSolidHeader(generateStl(100, 3));
    const truncated = exact.slice(0, exact.byteLength - 1);
    expect(parseModel(truncated, 'stl').triangles).toBe(parseModel(exact, 'stl').triangles - 1);
  });

  it('throws when an ASCII file has no facets or the text is not STL', () => {
    const text = (value: string) => new TextEncoder().encode(value).buffer as ArrayBuffer;
    expect(() => parseModel(text('solid empty\nendsolid empty\n'), 'stl')).toThrow(/no facets/);
    expect(() => parseModel(text('not an stl file\n'), 'stl')).toThrow(/not an STL/i);
  });

  const facet = 'facet normal 0 0 1\nouter loop\nvertex 0 0 0\nvertex 1 0 0\nvertex 0 1 0\nendloop\nendfacet\n';

  it('reads the facets of a text file that has no "solid" line', async () => {
    const { parseStlProgressive } = await import('@/lib/mesh/stl');
    const text = (value: string) => new TextEncoder().encode(value).buffer as ArrayBuffer;
    for (const file of [facet + facet, `; exported by a script\n${facet}`, `solid_part\n${facet}endsolid\n`]) {
      const expected = file.split('endfacet').length - 1;
      expect(parseModel(text(file), 'stl').triangles).toBe(expected);
      const sizes: number[] = [];
      expect(parseStlProgressive(text(file), (chunk) => sizes.push(chunk.triangles))).toBe(expected);
      expect(sizes).toEqual([expected]);
    }
  });

  // Windows PowerShell writes redirected output as UTF-16: byte by byte that is no text
  it('reads an ASCII file saved as UTF-16 as text, not as binary triangles', () => {
    const utf16 = (value: string, littleEndian: boolean) => {
      const out = new DataView(new ArrayBuffer(2 + value.length * 2));
      out.setUint16(0, 0xfeff, littleEndian);
      for (let i = 0; i < value.length; i++) out.setUint16(2 + i * 2, value.charCodeAt(i), littleEndian);
      return out.buffer as ArrayBuffer;
    };
    const file = `solid a\n${facet}${facet}endsolid a\n`;
    for (const littleEndian of [true, false]) {
      const mesh = parseModel(utf16(file, littleEndian), 'stl');
      expect(mesh.triangles).toBe(2);
      expect(Array.from(mesh.positions.slice(0, 9))).toEqual([0, 0, 0, 1, 0, 0, 0, 1, 0]);
    }
  });

  it('refuses binary data that is not triangles instead of drawing it', async () => {
    const { parseStlProgressive } = await import('@/lib/mesh/stl');
    // what an archive or a picture named .stl looks like: bytes without a pattern
    const noise = (bytes: number) => {
      const out = new Uint8Array(bytes);
      let state = 0x2545f491;
      for (let i = 0; i < bytes; i++) { state = (Math.imul(state, 1664525) + 1013904223) >>> 0; out[i] = state >>> 24; }
      new DataView(out.buffer).setUint32(80, 150, true); // a count that the size does not match
      return out.buffer as ArrayBuffer;
    };
    for (const bytes of [10_000, 84 + 50 * 3 + 7, 2_000_003]) {
      expect(() => parseModel(noise(bytes), 'stl')).toThrow(/not an STL/i);
      const sizes: number[] = [];
      expect(() => parseStlProgressive(noise(bytes), (chunk) => sizes.push(chunk.triangles))).toThrow(/not an STL/i);
      expect(sizes).toEqual([]);
    }
  });

  it('streams the complete triangles of a truncated binary file', async () => {
    const { parseStlProgressive } = await import('@/lib/mesh/stl');
    const exact = withSolidHeader(generateStl(100, 3));
    const truncated = exact.slice(0, exact.byteLength - 1);
    const sizes: number[] = [];
    const n = parseStlProgressive(truncated, (chunk) => sizes.push(chunk.triangles), 50);
    expect(n).toBe(parseModel(exact, 'stl').triangles - 1);
    expect(sizes.reduce((sum, size) => sum + size, 0)).toBe(n);
  });

  it('says how many triangles a file cut short is missing, and nothing for a whole one', async () => {
    const { parseStlProgressive } = await import('@/lib/mesh/stl');
    const exact = generateStl(100, 3);
    const all = parseModel(exact, 'stl').triangles;
    const cut = exact.slice(0, exact.byteLength - 50 * 7 - 20); // seven triangles and a part of the eighth
    expect(parseModel(cut, 'stl').missing).toBe(8);
    expect(parseModel(cut, 'stl').triangles).toBe(all - 8);
    expect(parseModel(exact, 'stl').missing).toBeUndefined();
    const padded = new Uint8Array(exact.byteLength + 3);
    padded.set(new Uint8Array(exact));
    expect(parseModel(padded.buffer as ArrayBuffer, 'stl').missing).toBeUndefined();
    const told: number[] = [];
    parseStlProgressive(cut, (_chunk, _total, missing) => told.push(missing), 50);
    expect(new Set(told)).toEqual(new Set([8]));
    parseStlProgressive(exact, (_chunk, _total, missing) => told.push(missing), 50);
    expect(told.at(-1)).toBe(0);
  });

  it('reads the records behind a count that was never written', async () => {
    const { parseStlProgressive } = await import('@/lib/mesh/stl');
    const exact = generateStl(100, 3);
    const whole = parseModel(exact, 'stl');
    const uncounted = exact.slice(0);
    new DataView(uncounted).setUint32(80, 0, true);
    const mesh = parseModel(uncounted, 'stl');
    expect(mesh.triangles).toBe(whole.triangles);
    expect(mesh.missing).toBeUndefined();
    expect(mesh.positions).toEqual(whole.positions);
    expect(parseStlProgressive(uncounted, () => {})).toBe(whole.triangles);
  });

  it('refuses a binary file without a triangle, like a text without a facet', async () => {
    const { parseStlProgressive } = await import('@/lib/mesh/stl');
    const text = (value: string) => new TextEncoder().encode(value).buffer as ArrayBuffer;
    const code = (run: () => unknown) => { try { run(); } catch (e) { return e instanceof MeshError ? e.code : `other: ${String(e)}`; } return 'no error'; };
    const empty = new ArrayBuffer(84); // a header that announces no triangle, and none follows
    const strayed = new ArrayBuffer(84 + 30); // the same, with a few bytes behind it
    const stump = new ArrayBuffer(84 + 30); // announces twelve and is cut inside the first
    new DataView(stump).setUint32(80, 12, true);
    const refused = (file: ArrayBuffer, why: string) => {
      expect(code(() => parseModel(file, 'stl'))).toBe(why);
      const chunks: number[] = [];
      expect(code(() => parseStlProgressive(file, (chunk) => chunks.push(chunk.triangles)))).toBe(why);
      expect(chunks).toEqual([]);
    };
    for (const file of [empty, strayed, text('solid empty\nendsolid empty\n')]) refused(file, 'stl_empty');
    // a download that broke off before the first triangle is cut short, not empty and not "no STL"
    for (const file of [stump, new Uint8Array([1, 2, 3]).buffer as ArrayBuffer, text('solid part\nfacet normal 0 0 1\nouter loop\nvertex 0 0')]) refused(file, 'stl_cut_short');
    refused(new ArrayBuffer(0), 'file_empty');
    refused(text('not an stl file\n'), 'stl_not_stl');
    const noise = new Uint8Array(5000).map((_, i) => (i * 197 + 91) % 256);
    refused(noise.buffer as ArrayBuffer, 'stl_not_stl');
  });

  // a download that reserved its space and never got its bytes: every record reads as a
  // triangle at the origin, and the count in front of them is zero as well
  it('refuses a file of zeros instead of counting its records as triangles', async () => {
    const { parseStlProgressive } = await import('@/lib/mesh/stl');
    const code = (run: () => unknown) => { try { run(); } catch (e) { return e instanceof MeshError ? e.code : `other: ${String(e)}`; } return 'no error'; };
    const announced = new ArrayBuffer(1_000_003);
    new DataView(announced).setUint32(80, 30_000, true); // a header arrived, the triangles did not
    const points = generateStl(100, 3).slice(0, 84 + 50 * 20 + 7); // every triangle one point, three times
    const view = new DataView(points);
    for (let i = 0; i < 20; i++) for (let f = 0; f < 9; f++) view.setFloat32(84 + i * 50 + 12 + f * 4, [3, 4, 5][f % 3]!, true);
    for (const file of [new ArrayBuffer(1_000_003), new ArrayBuffer(84 + 428), announced, points]) {
      expect(code(() => parseModel(file, 'stl'))).toBe('stl_not_stl');
      const chunks: number[] = [];
      expect(code(() => parseStlProgressive(file, (chunk) => chunks.push(chunk.triangles)))).toBe('stl_not_stl');
      expect(chunks).toEqual([]);
    }
  });

  it('reads keywords in capitals, with or without a control character in the name', () => {
    const shouted = facet.toUpperCase();
    for (const name of ['PART', 'PART\0\0']) {
      const mesh = parseModel(new TextEncoder().encode(`SOLID ${name}\n${shouted}${shouted}ENDSOLID ${name}\n`).buffer as ArrayBuffer, 'stl');
      expect(mesh.triangles).toBe(2);
      expect(Array.from(mesh.positions.slice(0, 9))).toEqual([0, 0, 0, 1, 0, 0, 0, 1, 0]);
      expect(mesh.truncated).toBeUndefined();
    }
  });

  it('reads a text file whose name is padded past the head that is looked at first', () => {
    const file = new TextEncoder().encode(`solid part${'\0'.repeat(600)}\n${facet}${facet}endsolid\n`).buffer as ArrayBuffer;
    expect(parseModel(file, 'stl').triangles).toBe(2);
  });

  it('says that a text file ends early, and nothing about one that is whole', async () => {
    const { parseStlProgressive } = await import('@/lib/mesh/stl');
    const text = (value: string) => new TextEncoder().encode(value).buffer as ArrayBuffer;
    const whole = `solid part\n${facet}${facet}${facet}endsolid part\n`;
    const early = (value: string) => {
      const mesh = parseModel(text(value), 'stl');
      let told: boolean | null = null;
      parseStlProgressive(text(value), (_chunk, _total, missing, truncated) => { expect(missing).toBe(0); told = truncated; });
      expect(told).toBe(!!mesh.truncated);
      return { triangles: mesh.triangles, truncated: !!mesh.truncated };
    };
    expect(early(whole)).toEqual({ triangles: 3, truncated: false });
    // cut inside the third facet, inside the last number of it, behind it, and inside "endsolid"
    expect(early(whole.slice(0, whole.indexOf('vertex', 2 * facet.length + 20)))).toEqual({ triangles: 2, truncated: true });
    // a last number with nothing behind it may be half a number: that facet does not count
    expect(early(whole.slice(0, whole.lastIndexOf('endloop') - 1))).toEqual({ triangles: 2, truncated: true });
    expect(early(whole.slice(0, whole.lastIndexOf('endloop')))).toEqual({ triangles: 3, truncated: true });
    expect(early(whole.slice(0, whole.lastIndexOf('endfacet') + 3))).toEqual({ triangles: 3, truncated: true });
    expect(early(whole.slice(0, whole.lastIndexOf('endsolid')))).toEqual({ triangles: 3, truncated: true });
    expect(early(whole.slice(0, whole.lastIndexOf('endsolid') + 5))).toEqual({ triangles: 3, truncated: true });
    // a file without a "solid" line owes no "endsolid": only a facet begun and not finished tells
    expect(early(`${facet}${facet}`)).toEqual({ triangles: 2, truncated: false });
    expect(early(`${facet}${facet}facet normal 0 0 1\nouter loop\nvertex 0 0 0\n`)).toEqual({ triangles: 2, truncated: true });
    // several solids in one file
    expect(early(`solid a\n${facet}endsolid a\nsolid b\n${facet}endsolid b\n`)).toEqual({ triangles: 2, truncated: false });
    expect(early(`solid a\n${facet}endsolid a\nsolid b\nendsolid b\n`)).toEqual({ triangles: 1, truncated: false });
    // the end of the first does not finish the second, wherever that one was cut
    for (const second of ['solid b\n', 'solid b\nfacet normal 0 0 1\nouter loop\nvertex 0 0', 'facet normal 0 0']) {
      expect(early(`solid a\n${facet}endsolid a\n${second}`), second).toEqual({ triangles: 1, truncated: true });
    }
  });

  it('leaves out a facet whose corners are no numbers', () => {
    const text = (value: string) => new TextEncoder().encode(value).buffer as ArrayBuffer;
    const mesh = parseModel(text(`solid part\n${facet}${facet.replace('vertex 1 0 0', 'vertex nan nan nan')}${facet}endsolid part\n`), 'stl');
    expect(mesh.triangles).toBe(2);
    expect(mesh.truncated).toBeUndefined();
    expect(mesh.positions.every(Number.isFinite)).toBe(true);
    // a normal that is none is common, and no reason to drop the triangle
    expect(parseModel(text(`solid part\n${facet.replace('0 0 1', 'nan nan nan')}endsolid part\n`), 'stl').triangles).toBe(1);
  });

  it('refuses a text that begins with a facet as cut short, not as no STL', () => {
    const text = (value: string) => new TextEncoder().encode(value).buffer as ArrayBuffer;
    for (const stump of ['facet normal 0 0 1\nouter loop\nvertex 0 0', 'facet normal']) {
      expect(() => parseModel(text(stump), 'stl'), stump).toThrow(expect.objectContaining({ code: 'stl_cut_short' }));
    }
  });

  it('reads a damaged binary file whose header talks about facets', () => {
    const exact = generateStl(100, 3);
    const padded = new Uint8Array(exact.byteLength + 1);
    padded.set(new Uint8Array(exact));
    padded.fill(0, 0, 80);
    padded.set(new TextEncoder().encode('solid facet normal preview'));
    expect(parseModel(padded.buffer as ArrayBuffer, 'stl').triangles).toBe(parseModel(exact, 'stl').triangles);
  });

  it('looks at every triangle before it refuses a file whose sample has no extent', () => {
    // 2048 records are sampled by every second one; those are collapsed to a point here
    const n = 2048;
    const file = new ArrayBuffer(84 + n * 50 + 3);
    const view = new DataView(file);
    view.setUint32(80, n, true);
    for (let i = 1; i < n; i += 2) view.setFloat32(84 + i * 50 + 12 + 3 * 4, 1, true);
    expect(parseModel(file, 'stl').triangles).toBe(n);
  });

  it('does not count what is missing by a header nobody can believe', async () => {
    const { parseStlProgressive } = await import('@/lib/mesh/stl');
    const exact = generateStl(100, 3);
    const all = parseModel(exact, 'stl').triangles;
    const unset = exact.slice(0);
    new DataView(unset).setUint32(80, 0xffffffff, true); // a field that was never set
    const mesh = parseModel(unset, 'stl');
    expect(mesh.triangles).toBe(all);
    expect(mesh.missing).toBeUndefined();
    expect(mesh.truncated).toBe(true);
    const told: Array<[number, boolean]> = [];
    parseStlProgressive(unset, (_chunk, _total, missing, truncated) => told.push([missing, truncated]), 50);
    expect(new Set(told.map(String))).toEqual(new Set(['0,true']));
    // a count the data falls short of by an amount a file can have is believed
    const short = exact.slice(0);
    new DataView(short).setUint32(80, all + 5_000_000, true);
    expect(parseModel(short, 'stl')).toMatchObject({ triangles: all, missing: 5_000_000 });
    expect(parseModel(short, 'stl').truncated).toBeUndefined();
  });

  // a name padded with zeros, or an escape in it, is no reason to read the facets as floats
  it('reads a text file as text although its first line holds a control character', async () => {
    const { parseStlProgressive } = await import('@/lib/mesh/stl');
    for (const name of ['part\0\0\0\0', 'part \x1b[0m', '\x01']) {
      const file = new TextEncoder().encode(`solid ${name}\n${facet}${facet}endsolid\n`).buffer as ArrayBuffer;
      const mesh = parseModel(file, 'stl');
      expect(mesh.triangles).toBe(2);
      expect(Array.from(mesh.positions.slice(0, 9))).toEqual([0, 0, 0, 1, 0, 0, 0, 1, 0]);
      expect(parseStlProgressive(file, () => {})).toBe(2);
    }
  });
});

describe('STL progressive (VIEW-1)', () => {
  it('streams binary files in slices that add up to the whole mesh', async () => {
    const { parseStlProgressive } = await import('@/lib/mesh/stl');
    const buf = generateStl(2500, 3);
    const whole = parseModel(buf.slice(0), 'stl');
    const chunks: Array<{ offset: number; triangles: number; positions: Float32Array }> = [];
    let total = 0;
    const n = parseStlProgressive(buf, (c, t) => { chunks.push(c); total = t; }, 1000);
    expect(n).toBe(whole.triangles);
    expect(total).toBe(whole.triangles);
    expect(chunks.length).toBe(Math.ceil(whole.triangles / 1000));
    expect(chunks.map((c) => c.offset)).toEqual(chunks.map((_, i) => i * 1000));
    const joined = new Float32Array(whole.triangles * 9);
    for (const c of chunks) joined.set(c.positions, c.offset * 9);
    expect(joined).toEqual(whole.positions);
  });
  it('delivers ASCII files as one slice', async () => {
    const { parseStlProgressive } = await import('@/lib/mesh/stl');
    const ascii = 'solid a\nfacet normal 0 0 1\nouter loop\nvertex 0 0 0\nvertex 1 0 0\nvertex 0 1 0\nendloop\nendfacet\nendsolid a\n';
    const chunks: number[] = [];
    const n = parseStlProgressive(new TextEncoder().encode(ascii).buffer as ArrayBuffer, (c) => chunks.push(c.triangles));
    expect(n).toBe(1);
    expect(chunks).toEqual([1]);
  });
});

describe('3MF production extension (Bambu Studio / OrcaSlicer)', () => {
  it('follows p:path components into 3D/Objects/*.model', () => {
    const part = '<?xml version="1.0"?><model xmlns="http://schemas.microsoft.com/3dmanufacturing/core/2015/02"><resources><object id="1" type="model"><mesh><vertices><vertex x="0" y="0" z="0"/><vertex x="10" y="0" z="0"/><vertex x="0" y="10" z="0"/></vertices><triangles><triangle v1="0" v2="1" v3="2"/></triangles></mesh></object></resources></model>';
    const root = '<?xml version="1.0"?><model xmlns="http://schemas.microsoft.com/3dmanufacturing/core/2015/02" xmlns:p="http://schemas.microsoft.com/3dmanufacturing/production/2015/06"><resources><object id="2" type="model"><components><component p:path="/3D/Objects/part_1.model" objectid="1" transform="1 0 0 0 1 0 0 0 1 5 0 0"/></components></object></resources><build><item objectid="2" transform="1 0 0 0 1 0 0 0 1 0 0 100"/></build></model>';
    const buf = generate3mf({ '3D/3dmodel.model': strToU8(root), '3D/Objects/part_1.model': strToU8(part) });
    const m = parse3mf(buf);
    expect(m.triangles).toBe(1);
    expect(Array.from(m.positions.slice(0, 3))).toEqual([5, 0, 100]);
  });
});

describe('3MF part names', () => {
  it('takes an escape that is none as part of the name', () => {
    const part = '<model><resources><object id="1"><mesh><vertices><vertex x="0" y="0" z="0"/><vertex x="1" y="0" z="0"/><vertex x="0" y="1" z="0"/></vertices><triangles><triangle v1="0" v2="1" v3="2"/></triangles></mesh></object></resources></model>';
    const root = (path: string) => `<model><resources><object id="2"><mesh><vertices><vertex x="0" y="0" z="0"/><vertex x="1" y="0" z="0"/><vertex x="0" y="1" z="0"/></vertices><triangles><triangle v1="0" v2="1" v3="2"/></triangles></mesh><components><component p:path="${path}" objectid="1"/></components></object></resources><build><item objectid="2"/></build></model>`;
    const parse = (path: string) => parse3mf(generate3mf({ '3D/3dmodel.model': strToU8(root(path)), '3D/Objects/50%.model': strToU8(part) })).triangles;
    expect(parse('/3D/Objects/50%.model')).toBe(2);
    // a part that is not there leaves the rest of the model
    expect(parse('/3D/Objects/60%.model')).toBe(1);
  });
});

describe('3MF colours', () => {
  it('decodes painted triangle states (PrusaSlicer / Bambu encoding)', async () => {
    const { paintState } = await import('@/lib/mesh/threemf');
    expect(paintState('8')).toBe(2);   // leaf, state 2
    expect(paintState('4')).toBe(1);   // leaf, state 1
    expect(paintState('0C')).toBe(3);  // leaf, state 3 = 11 + extra nibble 0
    expect(paintState('1C')).toBe(4);  // extra nibble 1
    expect(paintState('0')).toBe(0);
    expect(paintState('zz')).toBe(0);
  });
  it('core materials: object pid/pindex and per-triangle p1 become vertex colours', () => {
    const xml = '<?xml version="1.0"?><model xmlns="http://schemas.microsoft.com/3dmanufacturing/core/2015/02"><resources><basematerials id="5"><base name="red" displaycolor="#FF0000FF"/><base name="blue" displaycolor="#0000FF"/></basematerials><object id="1" type="model" pid="5" pindex="0"><mesh><vertices><vertex x="0" y="0" z="0"/><vertex x="1" y="0" z="0"/><vertex x="0" y="1" z="0"/><vertex x="0" y="0" z="1"/></vertices><triangles><triangle v1="0" v2="1" v3="2"/><triangle v1="0" v2="1" v3="3" pid="5" p1="1"/></triangles></mesh></object></resources><build><item objectid="1"/></build></model>';
    const m = parse3mf(generate3mf({ '3D/3dmodel.model': strToU8(xml) }));
    expect(m.triangles).toBe(2);
    expect(m.colors).toBeDefined();
    expect(Array.from(m.colors!.slice(0, 3))).toEqual([1, 0, 0]);
    expect(Array.from(m.colors!.slice(9, 12))).toEqual([0, 0, 1]);
  });
  it('Bambu projects: part extruders and paint_color map to filament colours', () => {
    const part = '<?xml version="1.0"?><model xmlns="http://schemas.microsoft.com/3dmanufacturing/core/2015/02"><resources><object id="1" type="model"><mesh><vertices><vertex x="0" y="0" z="0"/><vertex x="1" y="0" z="0"/><vertex x="0" y="1" z="0"/></vertices><triangles><triangle v1="0" v2="1" v3="2"/><triangle v1="0" v2="1" v3="2" paint_color="8"/></triangles></mesh></object><object id="2" type="model"><mesh><vertices><vertex x="0" y="0" z="0"/><vertex x="1" y="0" z="0"/><vertex x="0" y="1" z="0"/></vertices><triangles><triangle v1="0" v2="1" v3="2"/></triangles></mesh></object></resources></model>';
    const root = '<?xml version="1.0"?><model xmlns="http://schemas.microsoft.com/3dmanufacturing/core/2015/02" xmlns:p="http://schemas.microsoft.com/3dmanufacturing/production/2015/06"><resources><object id="18" type="model"><components><component p:path="/3D/Objects/object_20.model" objectid="1"/><component p:path="/3D/Objects/object_20.model" objectid="2"/></components></object></resources><build><item objectid="18"/></build></model>';
    const modelSettings = '<?xml version="1.0"?><config><object id="18"><metadata key="extruder" value="1"/><part id="1"><metadata key="extruder" value="1"/></part><part id="2"><metadata key="extruder" value="3"/></part></object></config>';
    const project = '{ "filament_colour": [ "#FF8040", "#FFFF00", "#000000", "#FFFFFF" ] }';
    const m = parse3mf(generate3mf({ '3D/3dmodel.model': strToU8(root), '3D/Objects/object_20.model': strToU8(part), 'Metadata/model_settings.config': strToU8(modelSettings), 'Metadata/project_settings.config': strToU8(project) }));
    expect(m.triangles).toBe(3);
    const rgb = (i: number) => Array.from(m.colors!.slice(i * 9, i * 9 + 3)).map((x) => Math.round(x * 255));
    expect(rgb(0)).toEqual([255, 128, 64]); // part 1: extruder 1
    expect(rgb(1)).toEqual([255, 255, 0]);  // painted state 2: filament 2
    expect(rgb(2)).toEqual([0, 0, 0]);      // part 2: extruder 3
  });
});

describe('3MF memory behaviour (#66)', () => {
  const tri = '<vertices><vertex x="0" y="0" z="0"/><vertex x="1" y="0" z="0"/><vertex x="0" y="1" z="0"/></vertices>';
  const model = (resources: string, build: string) => strToU8(`<?xml version="1.0"?><model><resources>${resources}</resources><build>${build}</build></model>`);

  it('sizes the output by counting: a mesh used by several components and items is repeated', () => {
    const xml = model(
      `<object id="1"><mesh>${tri}<triangles><triangle v1="0" v2="1" v3="2"/><triangle v1="0" v2="2" v3="1"/></triangles></mesh></object>`
      + '<object id="2"><components><component objectid="1"/><component objectid="1" transform="1 0 0 0 1 0 0 0 1 10 0 0"/></components></object>',
      '<item objectid="2"/><item objectid="2" transform="1 0 0 0 1 0 0 0 1 0 0 50"/><item objectid="1"/>',
    );
    const m = parse3mf(generate3mf({ '3D/3dmodel.model': xml }));
    expect(m.triangles).toBe(10);
    expect(m.positions.length).toBe(90);
    expect(m.normals.length).toBe(90);
    expect(m.colors).toBeUndefined();
    expect(Array.from(m.positions.slice(18, 21))).toEqual([10, 0, 0]);  // second component
    expect(Array.from(m.positions.slice(54, 57))).toEqual([10, 0, 50]); // second item, second component
    expect(Array.from(m.positions.slice(72, 75))).toEqual([0, 0, 0]);   // the plain item
  });

  it('gives earlier triangles the default colour when colour first shows up later in the file', () => {
    const xml = model(
      '<basematerials id="5"><base name="red" displaycolor="#FF0000"/></basematerials>'
      + `<object id="1"><mesh>${tri}<triangles><triangle v1="0" v2="1" v3="2"/></triangles></mesh></object>`
      + `<object id="2"><mesh>${tri}<triangles><triangle v1="0" v2="1" v3="2"/><triangle v1="0" v2="1" v3="2" pid="5" p1="0"/></triangles></mesh></object>`,
      '<item objectid="1"/><item objectid="2"/>',
    );
    const m = parse3mf(generate3mf({ '3D/3dmodel.model': xml }));
    expect(m.triangles).toBe(3);
    const rgb = (i: number) => Array.from(m.colors!.slice(i * 9, i * 9 + 3)).map((x) => Math.round(x * 255));
    expect(rgb(0)).toEqual([0x0f, 0x8b, 0x8d]);
    expect(rgb(1)).toEqual([0x0f, 0x8b, 0x8d]);
    expect(rgb(2)).toEqual([255, 0, 0]);
  });

  it('keeps vertices and indices in typed arrays, however many there are', () => {
    const n = 5000; // well past the initial capacity, so the buffers have to grow
    let vs = '', ts = '';
    for (let i = 0; i < n + 2; i++) vs += `<vertex x="${i}" y="${i % 7}" z="${i % 3}"/>`;
    for (let i = 0; i < n; i++) ts += `<triangle v1="${i}" v2="${i + 1}" v3="${i + 2}"/>`;
    const { objects } = parseModelXml(`<model><resources><object id="1"><mesh><vertices>${vs}</vertices><triangles>${ts}</triangles></mesh></object></resources></model>`);
    const mesh = objects.get('1')!.mesh!;
    expect(mesh.v).toBeInstanceOf(Float32Array);
    expect(mesh.t).toBeInstanceOf(Uint32Array);
    expect(mesh.v.length).toBe((n + 2) * 3);
    expect(mesh.t.length).toBe(n * 3);
    expect(Array.from(mesh.t.slice(-3))).toEqual([n - 1, n, n + 1]);
    expect(mesh.v[(n + 1) * 3]).toBe(n + 1);
    expect(mesh.colors).toBeUndefined();
    expect(mesh.paint).toBeUndefined();
  });

  it('refuses a model part that would inflate past the limit instead of exhausting memory', () => {
    const buf = generate3mf();
    expect(() => parse3mf(buf, 64)).toThrow(/too large to preview/);
    expect(parse3mf(buf).triangles).toBe(36);
  });

  it('inflates only the parts the build refers to: an unused oversized part is never read', () => {
    const one = `<object id="1"><mesh>${tri}<triangles><triangle v1="0" v2="1" v3="2"/></triangles></mesh></object>`;
    const root = model(one, '<item objectid="1"/>');
    const unused = strToU8(`<model>${' '.repeat(root.length * 20)}</model>`);
    const buf = generate3mf({ '3D/3dmodel.model': root, '3D/Objects/unused.model': unused });
    expect(parse3mf(buf, root.length).triangles).toBe(1);
  });

  it('treats one part referenced under two spellings as the same part', () => {
    const partXml = model(`<object id="1"><mesh>${tri}<triangles><triangle v1="0" v2="1" v3="2"/></triangles></mesh></object>`, '');
    const root = strToU8('<?xml version="1.0"?><model xmlns:p="http://schemas.microsoft.com/3dmanufacturing/production/2015/06"><resources><object id="2"><components>'
      + '<component p:path="/3D/Objects/my part.model" objectid="1"/><component p:path="/3D/Objects/my%20part.model" objectid="1" transform="1 0 0 0 1 0 0 0 1 7 0 0"/>'
      + '</components></object></resources><build><item objectid="2"/></build></model>');
    const m = parse3mf(generate3mf({ '3D/3dmodel.model': root, '3D/Objects/my part.model': partXml }));
    expect(m.triangles).toBe(2);
    expect(Array.from(m.positions.slice(9, 12))).toEqual([7, 0, 0]);
  });
});

// #123: the worker's protocol and the code that puts a mesh back together from it, run
// against each other. The main-thread thumbnail fallback waited for a `parsed` reply the
// worker never sent, so without OffscreenCanvas every model failed with "no geometry".
describe('mesh worker protocol', () => {
  const run = (buffer: ArrayBuffer, ext: string) => {
    const sent: MeshWorkerMessage[] = [];
    streamModel(buffer, ext, (m) => sent.push(m));
    return sent;
  };
  // (`toEqual` on millions of floats takes seconds)
  const same = (a: Float32Array, b: Float32Array) => a.length === b.length && a.every((v, i) => v === b[i]);
  const collect = (messages: MeshWorkerMessage[]) => {
    const feed = collectMesh();
    let mesh: ParsedMesh | null = null;
    for (const m of messages) {
      expect(mesh, 'nothing follows `done`').toBeNull();
      mesh = feed(m);
    }
    return mesh;
  };

  it('a binary STL sent in slices is collected into the mesh a direct parse gives', () => {
    const file = generateStl(250_000, 3); // slices are 100 000 triangles
    const direct = parseModel(file.slice(0), 'stl');
    const sent = run(file, 'stl');
    expect(sent.map((m) => m.type).filter((t) => t !== 'chunk')).toEqual(['begin', 'done']);
    expect(sent.filter((m) => m.type === 'chunk').length).toBeGreaterThan(1);
    // the worker says `ready` once before any file; a collector that sees it is not thrown off
    const mesh = collect([{ type: 'ready' }, ...sent])!;
    expect(mesh.triangles).toBe(direct.triangles);
    expect(same(mesh.positions, direct.positions)).toBe(true);
    expect(same(mesh.normals, direct.normals)).toBe(true);
    expect(mesh.colors).toBeUndefined();
  });
  it('other formats arrive as one slice, colours included', () => {
    for (const [file, ext] of [[generateObj(400, 1), 'obj'], [generate3mf(), '3mf']] as const) {
      const direct = parseModel(file.slice(0), ext);
      const sent = run(file, ext);
      expect(sent.map((m) => m.type)).toEqual(['begin', 'chunk', 'done']);
      const mesh = collect(sent)!;
      expect(mesh.triangles).toBe(direct.triangles);
      expect(mesh.positions).toEqual(direct.positions);
      expect(mesh.colors).toEqual(direct.colors);
    }
  });
  it('a file that does not parse is one error message, which the collector throws', () => {
    const sent = run(new TextEncoder().encode('v 0 0 0\n').buffer as ArrayBuffer, 'obj');
    expect(sent).toEqual([{ type: 'error', error: expect.stringMatching(/no faces/), code: 'obj_empty' }]);
    expect(() => collect(sent)).toThrow(/no faces/);
    expect(run(new ArrayBuffer(8), 'xyz')[0]).toMatchObject({ type: 'error' });
  });
  // what the viewer needs to say "cut short" and to put a refusal into the user's language
  it('a file cut short says how much is missing, and a refusal carries its code', () => {
    const exact = generateStl(100, 3);
    const cut = run(exact.slice(0, exact.byteLength - 50 * 7 - 20), 'stl');
    expect(cut.at(-1)).toMatchObject({ type: 'done', missing: 8 });
    expect(collect(cut)!.missing).toBe(8);
    const whole = run(exact, 'stl');
    expect(whole.at(-1)).not.toHaveProperty('missing');
    expect(collect(whole)!.missing).toBeUndefined();
    const empty = run(new ArrayBuffer(84), 'stl');
    expect(empty).toEqual([{ type: 'error', error: expect.any(String), code: 'stl_empty' }]);
    let thrown: unknown;
    try { collect(empty); } catch (e) { thrown = e; }
    expect(thrown).toBeInstanceOf(MeshError);
    expect((thrown as MeshError).code).toBe('stl_empty');
    // a text that ends early has no count to give, only the word
    const facet = 'facet normal 0 0 1\nouter loop\nvertex 0 0 0\nvertex 1 0 0\nvertex 0 1 0\nendloop\nendfacet\n';
    const early = run(new TextEncoder().encode(`solid part\n${facet}${facet}`).buffer as ArrayBuffer, 'stl');
    expect(early.at(-1)).toMatchObject({ type: 'done', truncated: true });
    expect(early.at(-1)).not.toHaveProperty('missing');
    expect(collect(early)!.truncated).toBe(true);
    expect(whole.at(-1)).not.toHaveProperty('truncated');
  });
  // every refusal of a parser has a code: the window has words for a code, not for a message
  it('every parser names why it refuses a file', () => {
    const code = (buffer: ArrayBuffer, ext: string) => {
      const sent = run(buffer, ext);
      expect(sent.map((m) => m.type)).toEqual(['error']);
      try { parseModel(buffer, ext); } catch (e) { expect(e).toBeInstanceOf(MeshError); expect((e as MeshError).code).toBe((sent[0] as { code?: string }).code); }
      return (sent[0] as { code?: string }).code;
    };
    const text = (value: string) => new TextEncoder().encode(value).buffer as ArrayBuffer;
    expect(code(text('v 0 0 0\n'), 'obj')).toBe('obj_empty');
    expect(code(generate3mf({ '3D/3dmodel.model': strToU8('<model></model>') }), '3mf')).toBe('threemf_empty');
    expect(code(new ArrayBuffer(8), 'step')).toBe('unsupported');
    for (const ext of ['stl', 'obj', '3mf']) expect(code(new ArrayBuffer(0), ext)).toBe('file_empty');
    // a download that broke off has lost the directory at the end of the zip
    const whole = generate3mf();
    expect(code(whole.slice(0, whole.byteLength - 40), '3mf')).toBe('threemf_damaged');
    expect(code(new TextEncoder().encode('no zip at all'.repeat(10)).buffer as ArrayBuffer, '3mf')).toBe('threemf_damaged');
    let large: unknown;
    try { parse3mf(generate3mf(), 64); } catch (e) { large = e; }
    expect(large).toBeInstanceOf(MeshError);
    expect((large as MeshError).code).toBe('too_large');
  });
  it('a collector is good for one file after another', () => {
    const feed = collectMesh();
    const first = run(generateObj(200, 1), 'obj').map(feed).at(-1)!;
    const second = run(generateObj(800, 2), 'obj').map(feed).at(-1)!;
    expect(second!.triangles).toBeGreaterThan(first!.triangles);
    expect(second!.positions.length).toBe(second!.triangles * 9);
  });
});

// A mesh worker that says nothing. Thumbnails are rendered one at a time, so a parse that
// waited forever for such a worker held up every picture after it.
describe('a mesh worker that does not answer', () => {
  afterEach(() => vi.useRealTimers());
  /** A worker as the test plays it: `say` is the worker posting a message. */
  const fake = () => {
    const w = { onmessage: null as ((e: MessageEvent<MeshWorkerMessage>) => void) | null, onerror: null as ((e: ErrorEvent) => void) | null, posted: [] as unknown[], terminated: false, postMessage(m: unknown) { this.posted.push(m); }, terminate() { this.terminated = true; } };
    return { worker: w, spawn: () => w as unknown as Worker, say: (m: MeshWorkerMessage) => w.onmessage?.({ data: m } as MessageEvent<MeshWorkerMessage>) };
  };

  it('is given up on when it never boots, and the file is parsed here', async () => {
    vi.useFakeTimers();
    const file = generateObj(200, 1);
    const direct = parseModel(file.slice(0), 'obj');
    const { worker, spawn } = fake();
    const mesh = parseViaWorker(spawn, file, 'obj');
    // the buffer went as a copy: the fallback still has it
    expect(worker.posted).toHaveLength(1);
    expect(file.byteLength).toBeGreaterThan(0);
    await vi.advanceTimersByTimeAsync(WORKER_BOOT_MS - 1);
    expect(worker.terminated).toBe(false);
    await vi.advanceTimersByTimeAsync(1);
    expect(worker.terminated).toBe(true);
    expect((await mesh).triangles).toBe(direct.triangles);
  });
  it('is an error when it booted and then went silent or failed: the file is not parsed on the UI thread', async () => {
    vi.useFakeTimers();
    const file = generateObj(200, 1);
    const { worker, spawn, say } = fake();
    const lost = expect(parseViaWorker(spawn, file, 'obj')).rejects.toMatchObject({ name: 'MeshError', code: 'worker_lost' });
    say({ type: 'ready' });
    await vi.advanceTimersByTimeAsync(WORKER_BOOT_MS + 1);
    expect(worker.terminated, 'a worker that booted gets the longer wait').toBe(false);
    await vi.advanceTimersByTimeAsync(WORKER_SILENCE_MS);
    expect(worker.terminated).toBe(true);
    await lost;
    const crashed = fake();
    const failed = expect(parseViaWorker(crashed.spawn, file, 'obj')).rejects.toMatchObject({ code: 'worker_lost' });
    crashed.say({ type: 'ready' });
    crashed.worker.onerror?.({ message: 'out of memory' } as ErrorEvent);
    await failed;
  });
  // After a sleep every timer is overdue at once: the first one that fires must not end it.
  it('gets to say a word after the computer slept', async () => {
    vi.useFakeTimers();
    const file = generateObj(200, 1);
    const { worker, spawn, say } = fake();
    const mesh = parseViaWorker(spawn, file, 'obj');
    say({ type: 'ready' });
    await vi.advanceTimersToNextTimerAsync();
    expect(worker.terminated).toBe(false);
    say({ type: 'alive' });
    await vi.advanceTimersToNextTimerAsync();
    expect(worker.terminated).toBe(false);
    streamModel(file.slice(0), 'obj', (m) => say(m));
    expect((await mesh).triangles).toBeGreaterThan(0);
    expect(vi.getTimerCount(), 'no timer is left behind').toBe(0);
  });
  it('is waited for as long as it says that it is alive', async () => {
    vi.useFakeTimers();
    const file = generateObj(200, 1);
    const { worker, spawn, say } = fake();
    const mesh = parseViaWorker(spawn, file, 'obj');
    say({ type: 'ready' });
    for (let i = 0; i < 5; i++) { await vi.advanceTimersByTimeAsync(WORKER_SILENCE_MS - 1); say({ type: 'alive' }); }
    expect(worker.terminated).toBe(false);
    streamModel(file.slice(0), 'obj', (m) => say(m));
    expect((await mesh).triangles).toBeGreaterThan(0);
  });
  it('says that it is alive while it parses, in every format, and not more often than needed', () => {
    const ascii = Array.from({ length: 9000 }, (_, i) => `facet normal 0 0 1\nouter loop\nvertex ${i} 0 0\nvertex ${i} 1 0\nvertex ${i} 0 1\nendloop\nendfacet`).join('\n');
    const vertices = '<vertex x="0" y="0" z="0"/><vertex x="1" y="0" z="0"/><vertex x="0" y="1" z="0"/>';
    const xml = `<model><resources><object id="1"><mesh><vertices>${vertices}</vertices><triangles>${'<triangle v1="0" v2="1" v3="2"/>'.repeat(9000)}</triangles></mesh></object></resources><build><item objectid="1"/></build></model>`;
    const files: Array<[string, ArrayBuffer]> = [
      ['stl', new TextEncoder().encode(`solid a\n${ascii}\nendsolid a\n`).buffer as ArrayBuffer],
      ['obj', generateObj(9000, 1)],
      ['3mf', generate3mf({ '3D/3dmodel.model': strToU8(xml) })],
    ];
    for (const [ext, file] of files) {
      // a clock on which every look costs half the time between two signs of life
      let now = 0;
      const clock = vi.spyOn(performance, 'now').mockImplementation(() => (now += ALIVE_MS / 2));
      const sent: string[] = [];
      streamModel(file, ext, (m) => sent.push(m.type));
      const looks = clock.mock.calls.length;
      clock.mockRestore();
      const alive = sent.filter((m) => m === 'alive').length;
      expect(alive, ext).toBeGreaterThan(0);
      expect(alive, ext).toBeLessThanOrEqual(looks / 2);
      expect(sent.slice(0, alive).every((m) => m === 'alive'), `${ext}: before the mesh`).toBe(true);
      expect(sent.at(-1), ext).toBe('done');
    }
  });
  it('is replaced by a parse here when it fails or cannot be started', async () => {
    const file = generateObj(200, 1);
    const { worker, spawn } = fake();
    const failing = parseViaWorker(spawn, file, 'obj');
    worker.onerror?.({ message: 'script error' } as ErrorEvent);
    expect((await failing).triangles).toBeGreaterThan(0);
    const none = await parseViaWorker(() => { throw new Error('no workers here'); }, file, 'obj');
    expect(none.triangles).toBeGreaterThan(0);
  });
  it('answers with the worker\'s mesh when it does its work, and with its error', async () => {
    const file = generateObj(200, 1);
    const direct = parseModel(file.slice(0), 'obj');
    const ok = fake();
    const mesh = parseViaWorker(ok.spawn, file, 'obj');
    ok.say({ type: 'ready' });
    streamModel(file.slice(0), 'obj', (m) => ok.say(m));
    expect((await mesh).positions).toEqual(direct.positions);
    expect(ok.worker.terminated).toBe(true);
    // a file that does not parse is the file's fault: no second try here
    const bad = fake();
    const failed = parseViaWorker(bad.spawn, file, 'obj');
    bad.say({ type: 'error', error: 'no faces' });
    await expect(failed).rejects.toThrow(/no faces/);
  });
});
