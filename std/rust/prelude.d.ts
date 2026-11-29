// Rust's prelude and std for `.rs/typescript`: the types and values a mapped
// Rust file names without importing them, and std's modules as ambient
// modules (`@rust/std/...`). The project compiles with `noLib`, so this file
// is every global there is: completion offers Rust's methods, never
// JavaScript's. List it in the tsconfig's `files`. What is not here is
// `any`: a missing std item never stops the rest. A script, not a module.

// ---- the globals TypeScript itself needs ----
interface Object {
	// Blanket trait methods every value has (`impl<T: Clone> ...`).
	clone<S>(this: S): $Owned<S>;
	to_owned<S>(this: S): $Owned<S>;
	to_string(): String;
	into<T>(): T;
	try_into<T>(): Result<T, any>;
	eq(other: this): bool;
	ne(other: this): bool;
	cmp(other: this): Ordering;
	partial_cmp(other: this): Option<Ordering>;
	as_ref(): this;
	as_mut(): this;
	borrow(): this;
	borrow_mut(): this;
	hash(state: any): void;
	fmt(f: any): Result<void, any>;
}
interface Function {}
interface CallableFunction extends Function {}
interface NewableFunction extends Function {}
interface IArguments { readonly length: number }
interface RegExp {}
interface Boolean {
	readonly $copy: true;
	then<T>(f: () => T): Option<T>;
	then_some<T>(value: T): Option<T>;
}
interface Symbol {}
interface SymbolConstructor { readonly iterator: unique symbol }
declare var Symbol: SymbolConstructor;
interface Iterable<T> { [Symbol.iterator](): JsIterator<T> }
interface JsIterator<T> { next(): { done: false; value: T } | { done: true; value: undefined } }
interface IterableIterator<T> extends JsIterator<T> { [Symbol.iterator](): IterableIterator<T> }
interface PromiseLike<T> { then<R>(done: (value: T) => R): PromiseLike<R> }
interface Promise<T> { then<R>(done: (value: T) => R): Promise<R> }
interface TemplateStringsArray extends Array<string> {}

// ---- primitives ----
// Numbers carry their Rust type as a brand, so hovers say `u64`, not
// `number` (nothing is checked, so the brand never stands in the way).
type $Rust<Name extends string> = number & { readonly $rust?: Name };
type i8 = $Rust<"i8">; type i16 = $Rust<"i16">; type i32 = $Rust<"i32">; type i64 = $Rust<"i64">; type i128 = $Rust<"i128">; type isize = $Rust<"isize">;
type u8 = $Rust<"u8">; type u16 = $Rust<"u16">; type u32 = $Rust<"u32">; type u64 = $Rust<"u64">; type u128 = $Rust<"u128">; type usize = $Rust<"usize">;
type f16 = $Rust<"f16">; type f32 = $Rust<"f32">; type f64 = $Rust<"f64">; type f128 = $Rust<"f128">;
type NonNullable<T> = T & {};
// A number's own Rust type, or `number` for an unbranded one (a literal).
type $Num<A> = A extends { readonly $rust?: infer K } ? ([NonNullable<K>] extends [string] ? A : number) : number;
type bool = boolean;
type char = string;
type str = string;
type $Ptr<T> = { readonly $pointer: T } & Copy;
// `&T` / `&mut T`: all of `T`, and `Copy` (a move never consumes a shared
// reference, and passing a `&mut` again reborrows it).
type $Ref<T> = T & Copy & { readonly $ref?: true };
// One with a named lifetime, which needn't borrow a method's receiver.
type $Free<T> = T & Copy;
// A referenced value cloned or copied: no reference any more.
type $Owned<T> = T & { readonly $ref?: never };
declare function $ref<T>(value: T): $Ref<T>;
declare function $str(text: str): $Free<str>;
// The locals a token-tree macro body names, read.
declare function $read(...names: any[]): void;

// ---- moves: a local the lowering tracks is a slot, filled or gone ----
declare const $filled: unique symbol;
declare const $emptied: unique symbol;
declare const $lending: unique symbol;
declare const $lendingMut: unique symbol;
declare const $mutating: unique symbol;
interface $Live<T> { readonly [$filled]: T }
interface $Gone<T> { readonly [$emptied]: T }
// Lent: a reference to it kept in a local is still used later.
interface $Lent<T> { readonly [$lending]: T }
// Mutably lent: a `&mut` to it kept in a local is still used later.
interface $LentMut<T> { readonly [$lendingMut]: T }
type $Slot<T> = $Live<T> | $Gone<T> | $Lent<T> | $LentMut<T>;
// A `&mut self` method's receiver: `this: this & $Mut`.
interface $Mut { readonly [$mutating]?: true }
declare function $lent<T>(slot: $Slot<T>): $Lent<T>;
declare function $lentMut<T>(slot: $Slot<T>): $LentMut<T>;
declare function $unlent<T>(slot: $Slot<T>): $Live<T>;
// Whether a value holds a reference (an elided `&` a method handed back,
// inside an `Option`, `Result`, tuple, array or iterator).
type $HoldsRef<X> = 0 extends (1 & X) ? false
	: "$ref" extends keyof X ? ([X] extends [{ readonly $ref?: infer R }] ? (true extends R ? true : false) : false)
	: [X] extends [OptionImpl<infer U>] ? $HoldsRef<U>
	: [X] extends [ResultImpl<infer A, any>] ? $HoldsRef<A>
	: [X] extends [{ readonly Item: infer I }] ? $HoldsRef<I>
	: [X] extends [readonly (infer E)[]] ? $HoldsRef<E>
	: false;
// `let r = v.method(..)`: `v` lent while `r` lives when what it got holds a
// reference (a union with `S`: an answer TypeScript can't work out stays
// "maybe lent").
// A holder TypeScript couldn't type (`any`, or an error, which turns every
// conditional type it meets into `any`) takes the first overload: only those
// are assignable to `never`. An answer that is still `any` reads as no borrow.
declare function $lentIf<T>(slot: $Slot<T>, holder: never): $Live<T>;
declare function $lentIf<T, H>(slot: $Slot<T>, holder: H): [$HoldsRef<H>] extends [false] ? $Live<T> : $Live<T> | $Lent<T>;// Whether `T`'s `method` takes `&mut self` (`"&mut"`: a `&mut` borrow).
type $Mutates<T, K> = K extends "&mut" ? true : K extends keyof T ? (T[K] extends (this: infer R, ...args: any) => any ? (typeof $mutating extends keyof R ? true : false) : false) : false;
// A method's receiver, or a `&mut` borrow: like `$use`. Mutating a lent slot
// is an error whose type says rustc's E0502; any use of a mutably lent one is
// E0499 (taking `&mut`) or E0502 (taking `&`), named after the place `N`.
// A part of a slot (`v.items`, `v[i]`) used as `method`'s receiver or `&mut`
// borrowed counts the same.
// (`slot` is the place's first word, where rustc points; `value` the part.)
type $Borrowing<S, V, K, B extends string, N extends string> = [Extract<S, $LentMut<any>>] extends [never]
	? ([Extract<S, $Lent<any>>] extends [never] ? S : $Mutates<V, K> extends true ? { readonly $error: "error[E0502]"; readonly $said: B } : S)
	: $Mutates<V, K> extends true ? { readonly $error: "error[E0499]"; readonly $said: `cannot borrow \`${N}\` as mutable more than once at a time` }
	: { readonly $error: "error[E0502]"; readonly $said: `cannot borrow \`${N}\` as immutable because it is also borrowed as mutable` };
declare function $recvAt<S, V, M extends string, K extends string, B extends string, N extends string>(slot: [Extract<S, $Gone<any>>] extends [never] ? $Borrowing<S, V, K, B, N> : { readonly $error: "error[E0382]"; readonly $said: M }, value: V, said: M, method: K, borrowed: B, place: N): V;
declare function $recv<S, M extends string, K extends string, B extends string, N extends string>(slot: [Extract<S, $Gone<any>>] extends [never] ? $Borrowing<S, S extends $Slot<infer T> ? T : S, K, B, N> : { readonly $error: "error[E0382]"; readonly $said: M }, said: M, method: K, borrowed: B, place: N): S extends $Slot<infer T> ? T : S;
// What a move leaves filled: `Copy` values, and what reads as one (`Option`,
// `Result`, arrays and tuples of them). A type parameter is one when its
// bounds say so.
type $CopyLike = number | string | boolean | bigint | symbol | null | undefined | void | Copy | ((...args: any) => any) | OptionImpl<$CopyLike> | ResultImpl<$CopyLike, $CopyLike> | readonly $CopyLike[];
declare function $slot<T>(value: T): $Slot<T>;
declare function $fill<T>(slot: $Slot<T>): $Live<T>;
// Assigning a slot fills it, whatever TypeScript made of its first value's
// type (`let mut x = None;` is an `Option<never>` slot). Assigning (or `+=`)
// while it is lent is an error whose type says rustc's E0506.
type $Assignable<S, N extends string> = [Extract<S, $Lent<any> | $LentMut<any>>] extends [never] ? S
	: { readonly $error: "error[E0506]"; readonly $said: `cannot assign to \`${N}\` because it is borrowed` };
declare function $refill<S, N extends string>(slot: $Assignable<S, N>, value: S extends $Slot<infer T> ? T : never, place: N): $Live<S extends $Slot<infer T> ? T : never>;
declare function $assign<S, N extends string>(slot: $Assignable<S, N>, place: N): S extends $Slot<infer T> ? T : S;
declare function $moved<T extends $CopyLike>(slot: $Slot<T>): $Live<T>;
// A value of a type nothing is known of (`unknown`) stays: no false error.
declare function $moved<T>(slot: $Slot<T>): unknown extends T ? $Live<T> : $Gone<T>;
// Reading a slot some path left gone, or one mutably lent, is an error whose
// type says rustc's (E0382, E0503).
declare function $use<S, M extends string, N extends string>(slot: [Extract<S, $Gone<any>>] extends [never]
	? ([Extract<S, $LentMut<any>>] extends [never] ? S : { readonly $error: "error[E0503]"; readonly $said: `cannot use \`${N}\` because it was mutably borrowed` })
	: { readonly $error: "error[E0382]"; readonly $said: M }, said: M, place: N): S extends $Slot<infer T> ? T : S;
// A read that moves (`f(v)`, `let w = v`): like `$use`, and moving a borrowed
// value is E0505; a `Copy` one only copies (E0503 while mutably borrowed). A
// value TypeScript can't type (`any`, `unknown`) never errors.
type $Taking<S, N extends string> = [Extract<S, $Lent<any> | $LentMut<any>>] extends [never] ? S
	: [S extends $Slot<infer T> ? T : S] extends [infer T] ? (0 extends (1 & T) ? S : unknown extends T ? S
		: [T] extends [$CopyLike] ? ([Extract<S, $LentMut<any>>] extends [never] ? S : { readonly $error: "error[E0503]"; readonly $said: `cannot use \`${N}\` because it was mutably borrowed` })
		: { readonly $error: "error[E0505]"; readonly $said: `cannot move out of \`${N}\` because it is borrowed` }) : S;
declare function $take<S, M extends string, N extends string>(slot: [Extract<S, $Gone<any>>] extends [never] ? $Taking<S, N> : { readonly $error: "error[E0382]"; readonly $said: M }, said: M, place: N): S extends $Slot<infer T> ? T : S;
declare function $peek<S>(slot: S): S extends $Slot<infer T> ? T : S;

// Methods keep their receiver's Rust type (`x.max(y)` on an `f32` is `f32`).
interface Number {
	readonly $copy: true;
	abs<T>(this: T): T;
	signum<T>(this: T): T;
	pow<T>(this: T, exp: u32): T;
	powi<T>(this: T, exp: i32): T;
	powf<T>(this: T, exp: T): T;
	sqrt<T>(this: T): T;
	cbrt<T>(this: T): T;
	exp<T>(this: T): T;
	ln<T>(this: T): T;
	log<T>(this: T, base: T): T;
	log2<T>(this: T): T;
	log10<T>(this: T): T;
	floor<T>(this: T): T;
	ceil<T>(this: T): T;
	round<T>(this: T): T;
	trunc<T>(this: T): T;
	fract<T>(this: T): T;
	sin<T>(this: T): T; cos<T>(this: T): T; tan<T>(this: T): T; asin<T>(this: T): T; acos<T>(this: T): T; atan<T>(this: T): T;
	atan2<T>(this: T, other: T): T;
	sin_cos<T>(this: T): [T, T];
	hypot<T>(this: T, other: T): T;
	to_radians<T>(this: T): T;
	to_degrees<T>(this: T): T;
	mul_add<T>(this: T, a: T, b: T): T;
	min<T>(this: T, other: T): T;
	max<T>(this: T, other: T): T;
	clamp<T>(this: T, min: T, max: T): T;
	is_nan(): bool;
	is_finite(): bool;
	is_sign_negative(): bool;
	is_sign_positive(): bool;
	rem_euclid<T>(this: T, other: T): T;
	div_euclid<T>(this: T, other: T): T;
	count_ones(): u32;
	leading_zeros(): u32;
	trailing_zeros(): u32;
	is_power_of_two(): bool;
	next_power_of_two<T>(this: T): T;
	saturating_add<T>(this: T, other: T): T;
	saturating_sub<T>(this: T, other: T): T;
	saturating_mul<T>(this: T, other: T): T;
	wrapping_add<T>(this: T, other: T): T;
	wrapping_sub<T>(this: T, other: T): T;
	wrapping_mul<T>(this: T, other: T): T;
	rotate_left<T>(this: T, n: u32): T;
	rotate_right<T>(this: T, n: u32): T;
	checked_add<T>(this: T, other: T): Option<T>;
	checked_sub<T>(this: T, other: T): Option<T>;
	checked_mul<T>(this: T, other: T): Option<T>;
	checked_div<T>(this: T, other: T): Option<T>;
	abs_diff<T>(this: T, other: T): T;
	to_le_bytes(): u8[];
	to_be_bytes(): u8[];
	to_bits(): u64;
}
interface $Int<T> { readonly MIN: T; readonly MAX: T; readonly BITS: u32; from(value: any): T; try_from(value: any): Result<T, any>; from_str_radix(text: str, radix: u32): Result<T, any>; from_le_bytes(bytes: u8[]): T; from_be_bytes(bytes: u8[]): T }
interface $Float<T> { readonly MIN: T; readonly MAX: T; readonly EPSILON: T; readonly INFINITY: T; readonly NEG_INFINITY: T; readonly NAN: T; from(value: any): T; from_bits(bits: u64): T; consts: any }
declare const i8: $Int<i8>; declare const i16: $Int<i16>; declare const i32: $Int<i32>; declare const i64: $Int<i64>; declare const i128: $Int<i128>; declare const isize: $Int<isize>;
declare const u8: $Int<u8>; declare const u16: $Int<u16>; declare const u32: $Int<u32>; declare const u64: $Int<u64>; declare const u128: $Int<u128>; declare const usize: $Int<usize>;
declare const f32: $Float<f32>; declare const f64: $Float<f64>;

// ---- str and String (`String` is the apparent type of every string) ----
interface String {
	len(): usize;
	is_empty(): bool;
	push(this: this & $Mut, c: char): void;
	push_str(this: this & $Mut, s: str): void;
	as_str(): str;
	trim(): str;
	trim_start(): str;
	trim_end(): str;
	chars(): Iter<char>;
	bytes(): Iter<u8>;
	lines(): Iter<str>;
	split(pattern: str | char): Iter<str>;
	split_whitespace(): Iter<str>;
	splitn(n: usize, pattern: str | char): Iter<str>;
	split_once(pattern: str | char): Option<[str, str]>;
	contains(pattern: str | char): bool;
	starts_with(pattern: str | char): bool;
	ends_with(pattern: str | char): bool;
	strip_prefix(prefix: str | char): Option<str>;
	strip_suffix(suffix: str | char): Option<str>;
	trim_start_matches(pattern: str | char): str;
	trim_end_matches(pattern: str | char): str;
	trim_matches(pattern: str | char): str;
	rsplit(pattern: str | char): Iter<str>;
	rsplit_once(pattern: str | char): Option<[str, str]>;
	rfind(pattern: str | char): Option<usize>;
	matches(pattern: str | char): Iter<str>;
	eq_ignore_ascii_case(other: str): bool;
	is_char_boundary(index: usize): bool;
	get(range: any): Option<str>;
	into_bytes(): u8[];
	into_boxed_str(): str;
	capacity(): usize;
	clear(this: this & $Mut): void;
	truncate(this: this & $Mut, n: usize): void;
	pop(this: this & $Mut): Option<char>;
	insert(this: this & $Mut, index: usize, c: char): void;
	insert_str(index: usize, s: str): void;
	remove(this: this & $Mut, index: usize): char;
	retain(this: this & $Mut, keep: (c: char) => bool): void;
	drain(this: this & $Mut, range: any): Iter<char>;
	find(pattern: str | char): Option<usize>;
	replace(from: str | char, to: str): String;
	to_lowercase(): String;
	to_uppercase(): String;
	to_ascii_lowercase(): String;
	to_ascii_uppercase(): String;
	parse<T>(): Result<T, any>;
	as_bytes(): u8[];
	repeat(n: usize): String;
	char_indices(): Iter<[usize, char]>;
	is_ascii_digit(): bool;
	is_alphabetic(): bool;
	is_alphanumeric(): bool;
	is_whitespace(): bool;
	to_digit(radix: u32): Option<u32>;
}
declare const String: {
	"new"(): String;
	from(s: str): String;
	with_capacity(n: usize): String;
	from_utf8(bytes: u8[]): Result<String, any>;
	from_utf8_lossy(bytes: u8[]): String;
};

// ---- Vec and slices: arrays with Rust's methods ----
type Vec<T> = Array<T>;
interface Array<T> {
	[index: number]: T;
	[Symbol.iterator](): JsIterator<T>;
	len(): usize;
	is_empty(): bool;
	push(this: this & $Mut, item: T): void;
	pop(this: this & $Mut): Option<T>;
	iter(): Iter<$Ref<T>>;
	iter_mut(this: this & $Mut): Iter<$Ref<T>>;
	into_iter(): Iter<T>;
	first(): Option<$Ref<T>>;
	last(): Option<$Ref<T>>;
	first_mut(this: this & $Mut): Option<$Ref<T>>;
	last_mut(this: this & $Mut): Option<$Ref<T>>;
	get(index: usize): Option<$Ref<T>>;
	get_mut(this: this & $Mut, index: usize): Option<$Ref<T>>;
	insert(this: this & $Mut, index: usize, item: T): void;
	remove(this: this & $Mut, index: usize): T;
	swap_remove(this: this & $Mut, index: usize): T;
	clear(this: this & $Mut): void;
	extend(this: this & $Mut, items: Iterable<T> | Iter<T>): void;
	extend_from_slice(items: T[]): void;
	contains(item: $Ref<T>): bool;
	retain(this: this & $Mut, keep: (item: $Ref<T>) => bool): void;
	sort(this: this & $Mut): void;
	sort_unstable(this: this & $Mut): void;
	sort_by(this: this & $Mut, compare: (a: $Ref<T>, b: $Ref<T>) => Ordering): void;
	sort_by_key<K>(this: this & $Mut, key: (item: $Ref<T>) => K): void;
	sort_unstable_by_key<K>(this: this & $Mut, key: (item: $Ref<T>) => K): void;
	binary_search(item: $Ref<T>): Result<usize, usize>;
	dedup(this: this & $Mut): void;
	reverse(this: this & $Mut): void;
	truncate(this: this & $Mut, n: usize): void;
	resize(this: this & $Mut, n: usize, value: T): void;
	drain(this: this & $Mut, range?: any): Iter<T>;
	to_vec(): T[];
	as_slice(): T[];
	as_mut_slice(): T[];
	swap(this: this & $Mut, a: usize, b: usize): void;
	split_at(n: usize): [T[], T[]];
	split_first(): Option<[$Ref<T>, $Ref<T[]>]>;
	split_last(): Option<[$Ref<T>, $Ref<T[]>]>;
	windows(n: usize): Iter<T[]>;
	chunks(n: usize): Iter<T[]>;
	chunks_exact(n: usize): Iter<T[]>;
	concat(): T;
	join(separator: str): String;
	fill(value: T): void;
	copy_from_slice(items: T[]): void;
	capacity(): usize;
	reserve(this: this & $Mut, n: usize): void;
	// fixed-size arrays (`[T; N]`)
	map<U>(f: (item: T) => U): U[];
	each_ref(): T[];
	starts_with(prefix: T[]): bool;
	ends_with(suffix: T[]): bool;
	into_boxed_slice(): T[];
	position(test: (item: T) => bool): Option<usize>;
	is_sorted(): bool;
	rotate_left(n: usize): void;
	rotate_right(n: usize): void;
	splice(range: any, items: Iterable<T> | Iter<T>): Iter<T>;
	split_off(this: this & $Mut, at: usize): T[];
	append(this: this & $Mut, other: T[]): void;
	dedup_by_key<K>(key: (item: T) => K): void;
}
declare const Vec: {
	"new"<T>(): T[];
	with_capacity<T>(n: usize): T[];
};

// ---- Option and Result: tagged unions with Rust's methods ----
interface OptionImpl<T> {
	is_some(): bool;
	is_none(): bool;
	is_some_and(test: (value: T) => bool): bool;
	unwrap(): T;
	expect(message: str): T;
	unwrap_or(fallback: T): T;
	unwrap_or_else(fallback: () => T): T;
	unwrap_or_default(): T;
	map<U>(f: (value: T) => U): Option<U>;
	map_or<U>(fallback: U, f: (value: T) => U): U;
	map_or_else<U>(fallback: () => U, f: (value: T) => U): U;
	and_then<U>(f: (value: T) => Option<U>): Option<U>;
	and<U>(other: Option<U>): Option<U>;
	or(other: Option<T>): Option<T>;
	or_else(f: () => Option<T>): Option<T>;
	ok_or<E>(error: E): Result<T, E>;
	ok_or_else<E>(error: () => E): Result<T, E>;
	filter(keep: (value: T) => bool): Option<T>;
	take(this: this & $Mut): Option<T>;
	replace(this: this & $Mut, value: T): Option<T>;
	insert(this: this & $Mut, value: T): T;
	get_or_insert(this: this & $Mut, value: T): T;
	get_or_insert_with(this: this & $Mut, f: () => T): T;
	zip<U>(other: Option<U>): Option<[T, U]>;
	cloned(): Option<$Owned<T>>;
	copied(): Option<$Owned<T>>;
	as_ref(): Option<$Ref<T>>;
	as_mut(this: this & $Mut): Option<$Ref<T>>;
	flatten(): T;
	iter(): Iter<$Ref<T>>;
	as_deref(): Option<$Ref<T>>;
}
type Option<T> = OptionImpl<T> & ({ readonly $variant: "Some"; 0: T } | { readonly $variant: "None" });
declare function Some<T>(value: T): Option<T>;
declare const None: Option<never>;

interface ResultImpl<T, E> {
	is_ok(): bool;
	is_err(): bool;
	unwrap(): T;
	expect(message: str): T;
	unwrap_err(): E;
	expect_err(message: str): E;
	unwrap_or(fallback: T): T;
	unwrap_or_else(fallback: (error: E) => T): T;
	unwrap_or_default(): T;
	map<U>(f: (value: T) => U): Result<U, E>;
	map_err<F>(f: (error: E) => F): Result<T, F>;
	map_or<U>(fallback: U, f: (value: T) => U): U;
	and_then<U>(f: (value: T) => Result<U, E>): Result<U, E>;
	or_else<F>(f: (error: E) => Result<T, F>): Result<T, F>;
	ok(): Option<T>;
	err(): Option<E>;
	as_ref(): Result<T, E>;
	as_mut(this: this & $Mut): Result<T, E>;
	iter(): Iter<T>;
}
type Result<T, E = any> = ResultImpl<T, E> & ({ readonly $variant: "Ok"; 0: T } | { readonly $variant: "Err"; 0: E });
declare function Ok<T>(value: T): Result<T, never>;
declare function Err<E>(error: E): Result<never, E>;

// ---- Ordering ----
type Ordering = { readonly $copy: true; readonly $type: "Ordering"; readonly $variant: "Less" | "Equal" | "Greater"; reverse(): Ordering; then(other: Ordering): Ordering; then_with(f: () => Ordering): Ordering; is_eq(): bool; is_lt(): bool; is_gt(): bool };

// ---- traits ----
// `Iterator`'s item is a member (`Item`) its methods read through `this`, so
// an impl's `type Item = T;` types every adapter; `Iter<T>` names one.
interface Iterator {
	readonly Item: unknown;
	next(this: this & $Mut): Option<this["Item"]>;
	map<U>(f: (item: this["Item"]) => U): Iter<U>;
	filter(keep: (item: this["Item"]) => bool): Iter<this["Item"]>;
	filter_map<U>(f: (item: this["Item"]) => Option<U>): Iter<U>;
	flat_map<U>(f: (item: this["Item"]) => Iterable<U> | Iter<U>): Iter<U>;
	flatten(): Iter<any>;
	enumerate(): Iter<[usize, this["Item"]]>;
	zip<U>(other: Iterable<U> | Iter<U>): Iter<[this["Item"], U]>;
	chain(other: Iterable<this["Item"]> | Iter<this["Item"]>): Iter<this["Item"]>;
	rev(): Iter<this["Item"]>;
	skip(n: usize): Iter<this["Item"]>;
	take(n: usize): Iter<this["Item"]>;
	skip_while(test: (item: this["Item"]) => bool): Iter<this["Item"]>;
	take_while(test: (item: this["Item"]) => bool): Iter<this["Item"]>;
	step_by(n: usize): Iter<this["Item"]>;
	cloned(): Iter<$Owned<this["Item"]>>;
	copied(): Iter<$Owned<this["Item"]>>;
	peekable(): Peekable<this["Item"]>;
	inspect(f: (item: this["Item"]) => void): Iter<this["Item"]>;
	collect<C = this["Item"][]>(): C;
	count(): usize;
	sum<S = this["Item"]>(): S;
	product<S = this["Item"]>(): S;
	any(test: (item: this["Item"]) => bool): bool;
	all(test: (item: this["Item"]) => bool): bool;
	find(test: (item: this["Item"]) => bool): Option<this["Item"]>;
	find_map<U>(f: (item: this["Item"]) => Option<U>): Option<U>;
	position(test: (item: this["Item"]) => bool): Option<usize>;
	for_each(f: (item: this["Item"]) => void): void;
	fold<A>(init: A, f: (acc: A, item: this["Item"]) => A): A;
	reduce(f: (a: this["Item"], b: this["Item"]) => this["Item"]): Option<this["Item"]>;
	min(): Option<this["Item"]>;
	max(): Option<this["Item"]>;
	min_by_key<K>(key: (item: this["Item"]) => K): Option<this["Item"]>;
	max_by_key<K>(key: (item: this["Item"]) => K): Option<this["Item"]>;
	min_by(compare: (a: this["Item"], b: this["Item"]) => Ordering): Option<this["Item"]>;
	max_by(compare: (a: this["Item"], b: this["Item"]) => Ordering): Option<this["Item"]>;
	last(): Option<this["Item"]>;
	nth(n: usize): Option<this["Item"]>;
	unzip<A = any, B = any>(): [A, B];
	partition<C = this["Item"][]>(test: (item: this["Item"]) => bool): [C, C];
}
type Iter<T> = Iterator & { readonly Item: T } & Iterable<T>;
type Peekable<T> = Iter<T> & { peek(): Option<T>; next_if(test: (item: T) => bool): Option<T> };
interface IntoIterator { readonly Item: unknown; into_iter(): Iter<this["Item"]> }
interface DoubleEndedIterator extends Iterator { next_back(): Option<this["Item"]> }
interface ExactSizeIterator extends Iterator { len(): usize }
interface Extend<T> { extend(items: Iterable<T> | Iter<T>): void }
interface FromIterator<T> {}
interface Clone {}
interface Copy { readonly $copy: true }
interface Default {}
interface Debug {}
interface Display {}
interface ToString {}
interface PartialEq<T = any> {}
interface Eq {}
interface PartialOrd<T = any> {}
interface Ord {}
interface Hash {}
interface Send {}
interface Sync {}
interface Sized {}
interface Unpin {}
interface Drop { drop(): void }
interface From<T> {}
interface Into<T> {}
interface TryFrom<T> {}
interface TryInto<T> {}
interface AsRef<T> {}
interface AsMut<T> {}
interface Error { source(): Option<Error> }
interface Deref { readonly Target: unknown }
interface DerefMut extends Deref {}
interface Add<R = any> { readonly Output: unknown }
interface Sub<R = any> { readonly Output: unknown }
interface Mul<R = any> { readonly Output: unknown }
interface Div<R = any> { readonly Output: unknown }
interface Neg { readonly Output: unknown }
interface Index<I = any> { readonly Output: unknown }
interface Future { readonly Output: unknown }

// ---- smart pointers and cells: their content ----
type Box<T> = T;
type Rc<T> = T;
type Arc<T> = T;
type Cow<T> = T;
interface $Pointer {
	"new"<T>(value: T): T;
	from<T>(value: T): T;
	pin<T>(value: T): T;
	clone<T>(value: T): T;
	ptr_eq<T>(a: T, b: T): bool;
	downgrade<T>(value: T): T;
	leak<T>(value: T): T;
	into_inner<T>(value: T): T;
	strong_count<T>(value: T): usize;
}
declare const Box: $Pointer;
declare const Rc: $Pointer;
declare const Arc: $Pointer;

// ---- maps and sets ----
interface HashMap<K, V> {
	get(key: $Ref<K>): Option<$Ref<V>>;
	get_mut(this: this & $Mut, key: $Ref<K>): Option<$Ref<V>>;
	insert(this: this & $Mut, key: K, value: V): Option<V>;
	remove(this: this & $Mut, key: $Ref<K>): Option<V>;
	contains_key(key: $Ref<K>): bool;
	entry(this: this & $Mut, key: K): any;
	keys(): Iter<$Ref<K>>;
	values(): Iter<$Ref<V>>;
	values_mut(this: this & $Mut): Iter<$Ref<V>>;
	iter(): Iter<[$Ref<K>, $Ref<V>]>;
	iter_mut(this: this & $Mut): Iter<[$Ref<K>, $Ref<V>]>;
	into_iter(): Iter<[K, V]>;
	into_keys(): Iter<K>;
	into_values(): Iter<V>;
	drain(this: this & $Mut): Iter<[K, V]>;
	extend(this: this & $Mut, items: Iterable<[K, V]> | Iter<[K, V]>): void;
	retain(this: this & $Mut, keep: (key: $Ref<K>, value: $Ref<V>) => bool): void;
	len(): usize;
	is_empty(): bool;
	clear(this: this & $Mut): void;
}
interface HashSet<T> {
	insert(this: this & $Mut, value: T): bool;
	remove(this: this & $Mut, value: $Ref<T>): bool;
	contains(value: $Ref<T>): bool;
	iter(): Iter<$Ref<T>>;
	into_iter(): Iter<T>;
	extend(this: this & $Mut, items: Iterable<T> | Iter<T>): void;
	len(): usize;
	is_empty(): bool;
	clear(this: this & $Mut): void;
	retain(this: this & $Mut, keep: (value: T) => bool): void;
}

// ---- trait fns without `self`: `Trait.$Static<Self, ...>`, which an
// implementing type's value extends (`#[derive(Default)]` gives `T::default()`) ----
declare namespace Default { interface $Static<Self> { default(): Self } }
declare namespace From { interface $Static<Self, T = any> { from(value: T): Self } }
declare namespace TryFrom { interface $Static<Self, T = any> { try_from(value: T): Result<Self, any> } }
declare namespace FromIterator { interface $Static<Self, T = any> { from_iter(items: Iterable<T> | Iter<T>): Self } }
declare namespace FromStr { interface $Static<Self> { from_str(text: str): Result<Self, any> } }
interface FromStr {}
declare namespace Clone { interface $Static<Self> {} }
declare namespace Copy { interface $Static<Self> {} }
declare namespace Debug { interface $Static<Self> {} }
declare namespace Display { interface $Static<Self> {} }
declare namespace PartialEq { interface $Static<Self, T = any> {} }
declare namespace Eq { interface $Static<Self> {} }
declare namespace PartialOrd { interface $Static<Self, T = any> {} }
declare namespace Ord { interface $Static<Self> {} }
declare namespace Hash { interface $Static<Self> {} }
declare namespace Send { interface $Static<Self> {} }
declare namespace Sync { interface $Static<Self> {} }
declare namespace Drop { interface $Static<Self> {} }
declare namespace Iterator { interface $Static<Self> {} }
declare namespace IntoIterator { interface $Static<Self> {} }
declare namespace Error { interface $Static<Self> {} }
declare namespace Deref { interface $Static<Self> {} }
declare namespace AsRef { interface $Static<Self, T = any> {} }
declare namespace Into { interface $Static<Self, T = any> {} }
declare namespace Add { interface $Static<Self, R = any> {} }
declare namespace Sub { interface $Static<Self, R = any> {} }
declare namespace Mul { interface $Static<Self, R = any> {} }
declare namespace Div { interface $Static<Self, R = any> {} }
declare namespace Neg { interface $Static<Self> {} }
declare namespace Index { interface $Static<Self, I = any> {} }
declare namespace Future { interface $Static<Self> {} }

// ---- operators: `a + b` lowers to `$add(a, b)`; `impl Add for X` adds
// `X: Output` to `$Add`, read by the left operand's `$type` ----
type $Out<A, Table> = 0 extends (1 & A) ? any : A extends number ? $Num<A> : A extends string ? String : A extends { readonly $type: infer N extends keyof Table } ? Table[N] : any;
interface $Add {}
interface $Sub {}
interface $Mul {}
interface $Div {}
interface $Rem {}
interface $Neg {}
declare function $add<A>(left: A, right: unknown): $Out<A, $Add>;
declare function $sub<A>(left: A, right: unknown): $Out<A, $Sub>;
declare function $mul<A>(left: A, right: unknown): $Out<A, $Mul>;
declare function $div<A>(left: A, right: unknown): $Out<A, $Div>;
declare function $rem<A>(left: A, right: unknown): $Out<A, $Rem>;
declare function $neg<A>(value: A): $Out<A, $Neg>;

// ---- what lowered bodies call ----
type Extract<T, U> = T extends U ? T : never;
// The variants of `T` tagged `V`; a type without variants (a struct) stays.
type $Variant<T, V> = [Extract<T, { readonly $variant: V }>] extends [never] ? T : Extract<T, { readonly $variant: V }>;
// A pattern's tag test; `path` is the pattern's path, kept for navigation.
declare function $is<T, V extends string>(value: T, variant: V, path?: unknown): value is $Variant<T, V>;
// A jump (`break`, `continue`, `return`) out of a value: never a value.
declare function $never(value?: unknown): never;
// Past a `match`'s arms: what none matched, which must be nothing (an `any`
// subject says nothing). TypeScript's error carries rustc's.
// (An object, so `number & ...` doesn't collapse to `never` and lose it.)
declare function $exhaustive<T>(rest: T & ([T] extends [never] ? unknown : 0 extends (1 & T) ? unknown : { readonly $error: "error[E0004]: non-exhaustive patterns" })): void;
// `*target = value`: a write through a reference.
declare function $set<T>(target: T, value: T): void;
declare function $try<T>(value: ResultImpl<T, any>): T;
declare function $try<T>(value: OptionImpl<T>): T;
declare function $try(value: any): any;
declare function $await<T>(value: PromiseLike<T> | T): T;
declare function $not<T>(value: T): T;
type Range<T> = Iter<T> & { readonly start: T; readonly end: T; contains(value: T): bool; is_empty(): bool };
declare function $range<T>(start?: T, end?: T): Range<T>;
declare function $index<T>(value: T[], index: Range<any>): T[];
declare function $index<T>(value: T[], index: number): T;
declare function $index(value: string, index: Range<any>): str;
declare function $index<K, V>(value: HashMap<K, V>, key: K): V;
declare function $index(value: any, index: any): any;
declare function $repeat<T>(value: T, n: usize): T[];
declare function $iter<T>(value: T[]): T[];
declare function $iter<K, V>(value: HashMap<K, V>): [K, V][];
declare function $iter<T>(value: HashSet<T>): T[];
declare function $iter<T>(value: { readonly Item: T }): T[];
declare function $iter(value: any): any[];
declare let $_: any;
declare function $macro(...args: any[]): any;

// ---- std's macros (`vec![a]` lowers to `$vec(a)`) ----
declare function $vec<T>(...items: T[]): T[];
declare function $format(...args: any[]): String;
declare function $format_args(...args: any[]): any;
declare function $print(...args: any[]): void;
declare function $println(...args: any[]): void;
declare function $eprint(...args: any[]): void;
declare function $eprintln(...args: any[]): void;
declare function $write(...args: any[]): Result<void, any>;
declare function $writeln(...args: any[]): Result<void, any>;
declare function $panic(...args: any[]): never;
declare function $unreachable(...args: any[]): never;
declare function $todo(...args: any[]): never;
declare function $unimplemented(...args: any[]): never;
declare function $assert(condition: bool, ...args: any[]): void;
declare function $assert_eq<T>(left: T, right: T, ...args: any[]): void;
declare function $assert_ne<T>(left: T, right: T, ...args: any[]): void;
declare function $debug_assert(condition: bool, ...args: any[]): void;
declare function $debug_assert_eq<T>(left: T, right: T, ...args: any[]): void;
declare function $debug_assert_ne<T>(left: T, right: T, ...args: any[]): void;
declare function $dbg<T>(value: T): T;
declare function $matches(value: any, ...patterns: any[]): bool;
declare function $concat(...args: any[]): str;
declare function $stringify(...args: any[]): str;
declare function $include_str(path: str): str;
declare function $include_bytes(path: str): u8[];
declare function $env(name: str): str;
declare function $line(): u32;
declare function $file(): str;
declare function $column(): u32;
declare function $cfg(...args: any[]): bool;

declare module "@rust/std/collections" {
	export type HashMap<K, V> = globalThis.HashMap<K, V>;
	export const HashMap: { "new"<K, V>(): globalThis.HashMap<K, V>; with_capacity<K, V>(n: usize): globalThis.HashMap<K, V> };
	export type HashSet<T> = globalThis.HashSet<T>;
	export const HashSet: { "new"<T>(): globalThis.HashSet<T>; with_capacity<T>(n: usize): globalThis.HashSet<T> };
	export type BTreeMap<K, V> = globalThis.HashMap<K, V>;
	export const BTreeMap: { "new"<K, V>(): globalThis.HashMap<K, V> };
	export type BTreeSet<T> = globalThis.HashSet<T>;
	export const BTreeSet: { "new"<T>(): globalThis.HashSet<T> };
	export type VecDeque<T> = T[];
	export const VecDeque: { "new"<T>(): T[]; with_capacity<T>(n: usize): T[] };
}
declare module "@rust/std/sync" {
	export type Arc<T> = T;
	export const Arc: $Pointer;
}
declare module "@rust/std/rc" {
	export type Rc<T> = T;
	export const Rc: $Pointer;
}
declare module "@rust/std/fmt" {
	export type Display = globalThis.Display;
	export type Debug = globalThis.Debug;
	export type Formatter = any;
	export type Result = globalThis.Result<void, any>;
}
declare module "@rust/std/cmp" {
	export type Ordering = globalThis.Ordering;
	export const Ordering: { Less: globalThis.Ordering; Equal: globalThis.Ordering; Greater: globalThis.Ordering };
}
declare module "@rust/std/error" {
	export type Error = globalThis.Error;
}
// Everything else in std, and every crate not mapped yet, reads as `any`.
declare module "@rust/*";
declare module "@rs/*";
declare module "@rs-root/*";
