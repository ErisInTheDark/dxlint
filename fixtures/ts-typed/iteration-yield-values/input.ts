declare const ids: string[];
declare const pairs: [string, number][];
declare const counted: Iterable<number, string>;
declare const loose: { [Symbol.iterator](): { next(): { done: boolean; value: number } } };

// A loop variable takes only what the iterator yields, never what it returns.
for (const id of ids) id;
for (const [name, count] of pairs) name;
for (const n of counted) n;

// `done: boolean` may be false: its value is yielded.
for (const n of loose) n;

// Read directly, a result is either: an array iterator returns `undefined`.
ids.values().next().value;
