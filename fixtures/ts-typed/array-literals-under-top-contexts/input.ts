interface Array<T> { length: number; [n: number]: T }
interface ReadonlyArray<T> { readonly length: number; readonly [n: number]: T }

declare function takeUnknown(x: unknown): void;
declare function takeAny(x: any): void;
declare function takeList(x: unknown[]): void;
declare function takePair(x: [number, string]): void;

takeUnknown([]);
takeUnknown([1]);
takeAny([1, "a"]);
takeList([1]);
takePair([1, "a"]);

const empty: unknown = [];
const loose: any = [true];
