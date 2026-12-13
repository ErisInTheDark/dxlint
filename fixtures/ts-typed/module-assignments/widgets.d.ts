declare module "widgets" {
  interface WidgetClass {
    readonly size: number;
  }
  export type Widget = WidgetClass;
  export namespace Widget {
    type Size = number;
  }
  export const Widget: (size: number) => WidgetClass;
}
