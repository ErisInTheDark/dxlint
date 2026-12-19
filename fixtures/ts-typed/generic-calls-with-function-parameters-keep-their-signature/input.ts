interface Comp { add(): this }
type Source = Comp | "h2" | "span";
type FromSource<S extends Source> = S extends Comp ? S : Comp;
declare function make<S extends Source>(source: S, builder: Function): FromSource<S>;
declare function plain(source: Source, builder: Function): Comp;

function Build(this: Comp | void): Comp {
	make("h2", Build).add();
	make(this ?? "h2", Build).add();
	plain("h2", Build).add();
	return make("span", Build);
}
export {};
