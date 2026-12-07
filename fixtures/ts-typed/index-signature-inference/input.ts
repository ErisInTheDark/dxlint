declare const record: Record<string, { x: number }>;
declare const indexed: { [key: string]: boolean };
declare const named: { a: number; b: string };
declare const list: string[];
declare function values<T> (o: { [s: string]: T }): T[];
declare function first (o: number): string;
declare function first (o: unknown): boolean;

// An index signature infers its value type from the argument's: its own
// index signature, or each named member.
values(record);
values(indexed);
values(named);

// The first overload that fits is the call's, not the catch-all after it.
Object.values(record);
Object.values(list);
first(1);

// What was inferred, read back.
values(record)[0].x;
Object.values(record)[0].x;
