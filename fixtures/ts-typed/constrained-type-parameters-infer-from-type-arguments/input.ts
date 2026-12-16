interface Array<T> { length: number; [n: number]: T }
interface Tag<T> { }
declare function free<S>(t: Tag<S>): S;
declare function bound<S extends string | number>(t: Tag<S>): S;
declare const t: Tag<string>;
const a = free(t);
const b = bound(t);
