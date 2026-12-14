interface Clock { readonly tick: number }
interface Window { readonly title: string }
declare var clock: Clock;
declare function later(ms: number): number;
declare class Fault { readonly code: number }
declare var self: Window & typeof globalThis;

// Members are the globals of that name.
globalThis.clock.tick;
globalThis.later(1);
new globalThis.Fault().code;

// `typeof globalThis` gives the same members.
self.title;
self.clock.tick;

// A module's `declare global` block adds to it.
globalThis.bridge.call("x");
