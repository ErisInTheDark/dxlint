interface Timer { readonly timer: true }
declare function wait(handler: string | (() => void), ms: number): number;
declare function wait<A extends unknown[]>(callback: (...args: A) => void, ms: number, ...args: A): Timer;
declare const loose: any;
declare const typed: () => void;

// `any` matches no overload exactly: the first one it is assignable to wins.
wait(loose, 1);
// A typed callback fits the first overload exactly.
wait(typed, 1);
