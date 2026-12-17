/// <reference lib="webworker" />
// Parses one model file (STL, OBJ, 3MF) off the main thread. What it says while it does is
// `MeshWorkerMessage` in `@/lib/mesh/stream`, where the parsing itself lives too.
import { streamModel, type MeshWorkerMessage } from '@/lib/mesh/stream';

export type { MeshWorkerMessage } from '@/lib/mesh/stream';

const post = (m: MeshWorkerMessage, transfer: Transferable[] = []) => (self as unknown as Worker).postMessage(m, transfer);

// Tells the page the worker script loaded and runs; without it within a few seconds the
// viewer parses on the main thread instead of waiting on a worker that never booted.
post({ type: 'ready' });

self.onmessage = (e: MessageEvent<{ buffer: ArrayBuffer; ext: string }>) => streamModel(e.data.buffer, e.data.ext, post);
