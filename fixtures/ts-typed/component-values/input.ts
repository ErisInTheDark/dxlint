interface Div { readonly div: true }
interface Span { readonly span: true }
interface TagMap { div: Div; span: Span }
interface Style<O> { readonly owner: O }
declare class ComponentClass<E> {
  readonly element: E;
  get style(): Style<this>;
  get self(): this;
}
type ComponentConstructor = {
  (): ComponentClass<Span>;
  <N extends keyof TagMap>(tag: N): ComponentClass<TagMap[N]>;
  <E extends Div | Span>(element: E): ComponentClass<E>;
};
declare const Component: ComponentConstructor;
interface Hooks { readonly shell: ComponentClass<Div>; readonly owner: string }
declare function dialog(definition: { build(hooks: Hooks): unknown }): void;

// The tag overload, chosen among rivals.
Component("div").element;
Component().element;

// A getter's `this` is the class declaring it.
Component("div").style.owner;
Component("span").self.element;

// A callback the call types leaves the overload to the other arguments.
declare function listen<K extends keyof TagMap>(type: K, listener: (value: TagMap[K]) => unknown): void;
declare function listen(type: string, listener: (value: number) => unknown): void;
listen("div", value => { value; });

// Destructured parameters take the callback's contextual parameter.
dialog({ build({ shell }) { shell.element; } });
dialog({ build: ({ owner }) => { owner; } });
