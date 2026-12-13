interface ComponentClass {
  readonly tag: string;
}
export type Component = ComponentClass;
export namespace Component {
  interface Options {
    readonly id: string;
  }
}
export const Component: (tag: string) => ComponentClass;
