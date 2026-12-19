type Builder<PARAMS extends readonly unknown[] = unknown[], RESULT extends Component = Component, HOST extends Component | void = Component | void> =
	(this: HOST, ...params: PARAMS) => RESULT;
interface Component<ELEMENT extends object = object> {
	element: ELEMENT;
	and<SELF extends Component, PARAMS extends readonly unknown[], RESULT extends Component>(
		this: SELF,
		builder: Builder<PARAMS, RESULT, SELF>,
		...params: NoInfer<PARAMS>
	): SELF & RESULT;
	and<T>(builder: typeof Sortable, input: readonly T[], options: { item: T }): this & { sorted: T[] };
}
interface Component<ELEMENT extends object = object> {
	name: string;
}
declare function Sortable(): Component;
interface MarkedExtensions { marked: number }
interface Marked extends Component, MarkedExtensions { }
declare const root: Component<{ div: true }>;
declare function Mark(this: Component | void, label: string): Marked;

const marked = root.and(Mark, "x");
export const count = marked.marked;
export const name = marked.name;
