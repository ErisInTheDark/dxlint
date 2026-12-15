interface Array<T> { length: number; [n: number]: T }
interface Plain<T> { plain: T }
interface ReadonlyArray<T> {
  readonly length: number;
  readonly [n: number]: T;
  filter<S extends T>(predicate: (value: T, index: number, array: readonly T[]) => value is S, thisArg?: any): S[];
  filter(predicate: (value: T, index: number, array: readonly T[]) => unknown, thisArg?: any): Plain<T>;
}

declare const kinds: ReadonlyArray<string | number>;
declare const allowed: { has(x: string | number): boolean };

const kept = kinds.filter(kind => allowed.has(kind));
const named = kinds.filter(function (kind) { return allowed.has(kind) });
