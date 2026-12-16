interface Array<T> { length: number; [n: number]: T }
interface Plain<T> { plain: T }
interface ReadonlyArray<T> {
  readonly length: number;
  readonly [n: number]: T;
  filter<S extends T>(predicate: (value: T, index: number, array: readonly T[]) => value is S, thisArg?: any): S[];
  filter(predicate: (value: T, index: number, array: readonly T[]) => unknown, thisArg?: any): Plain<T>;
}

declare const kinds: ReadonlyArray<string | number>;
declare function isText(x: unknown): x is string;
declare function pick<S extends string | number>(guard: (value: string | number) => value is S): S;

const named = kinds.filter(isText);
const inline = kinds.filter((x): x is string => typeof x === "string");
const plain = kinds.filter(x => typeof x === "string");
const direct = pick(isText);
