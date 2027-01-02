type Numbers = Float32Array | Uint32Array | Int32Array | Int16Array;
/**
 * Append-only typed array that doubles when full. The parsers keep everything per vertex and
 * per triangle in these: plain `number[]` lists cost about 1 GB for 2 million triangles (#66).
 */
export class Buf<T extends Numbers> {
  n = 0;
  constructor(private a: T) {}
  push(x: number) {
    if (this.n === this.a.length) {
      const b = new (this.a.constructor as new (n: number) => T)(this.a.length * 2);
      b.set(this.a);
      this.a = b;
    }
    this.a[this.n++] = x;
  }
  view(): T { return this.a.subarray(0, this.n) as T; }
}
