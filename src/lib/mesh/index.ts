import { parseObj } from './obj';
import { parseStl } from './stl';
import { parse3mf } from './threemf';
import { MeshError, PREVIEWABLE, type Alive, type ParsedMesh } from './types';

export { PREVIEWABLE, extOf } from './types';
export type { ParsedMesh } from './types';

/** Dispatches on the file extension. Throws for formats without a parser, and for a file without a byte. */
export function parseModel(buffer: ArrayBuffer, ext: string, alive?: Alive): ParsedMesh {
  if (buffer.byteLength === 0) throw new MeshError('file_empty', 'The file is empty (0 bytes)');
  switch (ext.toLowerCase()) {
    case 'stl': return parseStl(buffer, alive);
    case 'obj': return parseObj(buffer, alive);
    case '3mf': return parse3mf(buffer, undefined, alive);
    default: throw new MeshError('unsupported', `no parser for .${ext}`);
  }
}

export function canPreview(name: string): boolean {
  return PREVIEWABLE.has(name.split('.').pop()?.toLowerCase() ?? '');
}
