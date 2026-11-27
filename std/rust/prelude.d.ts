// Rust's prelude and std for `.rs/typescript`: the types and values a mapped
// Rust file names without importing them, and std's modules as ambient
// modules (`@rust/std/...`). The project compiles with `noLib`, so this file
// is every global there is: completion offers Rust's methods, never
// JavaScript's. List it in the tsconfig's `files`. What is not here is
// `any`: a missing std item never stops the rest. A script, not a module.

// ---- the globals TypeScript itself needs ----
interface Object {
	// Blanket trait methods every value has (`impl<T: Clone> ...`).
	clone(): this;
	to_owned(): this;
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
type i8 = number; type i16 = number; type i32 = number; type i64 = number; type i128 = number; type isize = number;
type u8 = number; type u16 = number; type u32 = number; type u64 = number; type u128 = number; type usize = number;
type f16 = number; type f32 = number; type f64 = number; type f128 = number;
type bool = boolean;
type char = string;
type str = string;
type $Ptr<T> = { readonly $pointer: T };

interface Number {
	abs(): this;
	signum(): this;
	pow(exp: u32): this;
	powi(exp: i32): this;
	powf(exp: this): this;
	sqrt(): this;
	cbrt(): this;
	exp(): this;
	ln(): this;
	log(base: this): this;
	log2(): this;
	log10(): this;
	floor(): this;
	ceil(): this;
	round(): this;
	trunc(): this;
	fract(): this;
	sin(): this; cos(): this; tan(): this; asin(): this; acos(): this; atan(): this;
	atan2(other: this): this;
	sin_cos(): [this, this];
	hypot(other: this): this;
	to_radians(): this;
	to_degrees(): this;
	mul_add(a: this, b: this): this;
	min(other: this): this;
	max(other: this): this;
	clamp(min: this, max: this): this;
	is_nan(): bool;
	is_finite(): bool;
	is_sign_negative(): bool;
	is_sign_positive(): bool;
	rem_euclid(other: this): this;
	div_euclid(other: this): this;
	count_ones(): u32;
	leading_zeros(): u32;
	trailing_zeros(): u32;
	is_power_of_two(): bool;
	next_power_of_two(): this;
	saturating_add(other: this): this;
	saturating_sub(other: this): this;
	saturating_mul(other: this): this;
	wrapping_add(other: this): this;
	wrapping_sub(other: this): this;
	wrapping_mul(other: this): this;
	checked_add(other: this): Option<this>;
	checked_sub(other: this): Option<this>;
	checked_mul(other: this): Option<this>;
	checked_div(other: this): Option<this>;
	abs_diff(other: this): this;
	to_le_bytes(): u8[];
	to_be_bytes(): u8[];
	to_bits(): number;
}
interface $Int { readonly MIN: number; readonly MAX: number; readonly BITS: u32; from(value: any): number; try_from(value: any): Result<number, any>; from_str_radix(text: str, radix: u32): Result<number, any>; from_le_bytes(bytes: u8[]): number; from_be_bytes(bytes: u8[]): number }
interface $Float { readonly MIN: number; readonly MAX: number; readonly EPSILON: number; readonly INFINITY: number; readonly NEG_INFINITY: number; readonly NAN: number; from(value: any): number; from_bits(bits: number): number; consts: any }
declare const i8: $Int; declare const i16: $Int; declare const i32: $Int; declare const i64: $Int; declare const i128: $Int; declare const isize: $Int;
declare const u8: $Int; declare const u16: $Int; declare const u32: $Int; declare const u64: $Int; declare const u128: $Int; declare const usize: $Int;
declare const f32: $Float; declare const f64: $Float;

// ---- str and String (`String` is the apparent type of every string) ----
interface String {
	len(): usize;
	is_empty(): bool;
	push(c: char): void;
	push_str(s: str): void;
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
	clear(): void;
	truncate(n: usize): void;
	pop(): Option<char>;
	insert(index: usize, c: char): void;
	insert_str(index: usize, s: str): void;
	remove(index: usize): char;
	retain(keep: (c: char) => bool): void;
	drain(range: any): Iter<char>;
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
	push(item: T): void;
	pop(): Option<T>;
	iter(): Iter<T>;
	iter_mut(): Iter<T>;
	into_iter(): Iter<T>;
	first(): Option<T>;
	last(): Option<T>;
	first_mut(): Option<T>;
	last_mut(): Option<T>;
	get(index: usize): Option<T>;
	get_mut(index: usize): Option<T>;
	insert(index: usize, item: T): void;
	remove(index: usize): T;
	swap_remove(index: usize): T;
	clear(): void;
	extend(items: Iterable<T> | Iter<T>): void;
	extend_from_slice(items: T[]): void;
	contains(item: T): bool;
	retain(keep: (item: T) => bool): void;
	sort(): void;
	sort_unstable(): void;
	sort_by(compare: (a: T, b: T) => Ordering): void;
	sort_by_key<K>(key: (item: T) => K): void;
	sort_unstable_by_key<K>(key: (item: T) => K): void;
	binary_search(item: T): Result<usize, usize>;
	dedup(): void;
	reverse(): void;
	truncate(n: usize): void;
	resize(n: usize, value: T): void;
	drain(range?: any): Iter<T>;
	to_vec(): T[];
	as_slice(): T[];
	as_mut_slice(): T[];
	swap(a: usize, b: usize): void;
	split_at(n: usize): [T[], T[]];
	split_first(): Option<[T, T[]]>;
	split_last(): Option<[T, T[]]>;
	windows(n: usize): Iter<T[]>;
	chunks(n: usize): Iter<T[]>;
	chunks_exact(n: usize): Iter<T[]>;
	concat(): T;
	join(separator: str): String;
	fill(value: T): void;
	copy_from_slice(items: T[]): void;
	capacity(): usize;
	reserve(n: usize): void;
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
	split_off(at: usize): T[];
	append(other: T[]): void;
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
	take(): Option<T>;
	replace(value: T): Option<T>;
	insert(value: T): T;
	get_or_insert(value: T): T;
	get_or_insert_with(f: () => T): T;
	zip<U>(other: Option<U>): Option<[T, U]>;
	cloned(): Option<T>;
	copied(): Option<T>;
	as_ref(): Option<T>;
	as_mut(): Option<T>;
	flatten(): T;
	iter(): Iter<T>;
	as_deref(): Option<T>;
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
	as_mut(): Result<T, E>;
	iter(): Iter<T>;
	context(message: any): Result<T, any>;
	with_context(message: () => any): Result<T, any>;
}
type Result<T, E = any> = ResultImpl<T, E> & ({ readonly $variant: "Ok"; 0: T } | { readonly $variant: "Err"; 0: E });
declare function Ok<T>(value: T): Result<T, never>;
declare function Err<E>(error: E): Result<never, E>;

// ---- Ordering ----
type Ordering = { readonly $type: "Ordering"; readonly $variant: "Less" | "Equal" | "Greater"; reverse(): Ordering; then(other: Ordering): Ordering; then_with(f: () => Ordering): Ordering; is_eq(): bool; is_lt(): bool; is_gt(): bool };

// ---- traits ----
// `Iterator`'s item is a member (`Item`) its methods read through `this`, so
// an impl's `type Item = T;` types every adapter; `Iter<T>` names one.
interface Iterator {
	readonly Item: unknown;
	next(): Option<this["Item"]>;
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
	cloned(): Iter<this["Item"]>;
	copied(): Iter<this["Item"]>;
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
interface Copy {}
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
	get(key: K): Option<V>;
	get_mut(key: K): Option<V>;
	insert(key: K, value: V): Option<V>;
	remove(key: K): Option<V>;
	contains_key(key: K): bool;
	entry(key: K): any;
	keys(): Iter<K>;
	values(): Iter<V>;
	values_mut(): Iter<V>;
	iter(): Iter<[K, V]>;
	iter_mut(): Iter<[K, V]>;
	into_iter(): Iter<[K, V]>;
	into_keys(): Iter<K>;
	into_values(): Iter<V>;
	drain(): Iter<[K, V]>;
	extend(items: Iterable<[K, V]> | Iter<[K, V]>): void;
	retain(keep: (key: K, value: V) => bool): void;
	len(): usize;
	is_empty(): bool;
	clear(): void;
}
interface HashSet<T> {
	insert(value: T): bool;
	remove(value: T): bool;
	contains(value: T): bool;
	iter(): Iter<T>;
	into_iter(): Iter<T>;
	extend(items: Iterable<T> | Iter<T>): void;
	len(): usize;
	is_empty(): bool;
	clear(): void;
	retain(keep: (value: T) => bool): void;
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
type $Out<A, Table> = 0 extends (1 & A) ? any : A extends number ? number : A extends string ? String : A extends { readonly $type: infer N extends keyof Table } ? Table[N] : any;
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
declare function $info(...args: any[]): void;
declare function $warn(...args: any[]): void;
declare function $error(...args: any[]): void;
declare function $debug(...args: any[]): void;
declare function $trace(...args: any[]): void;
declare function $anyhow(...args: any[]): any;
declare function $bail(...args: any[]): never;
declare function $ensure(condition: bool, ...args: any[]): void;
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
