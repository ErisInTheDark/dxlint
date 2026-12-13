type Dictionary<K extends string, V> = { [P in K]: V };
type Reducer = { reduce: (callback: (arg: any) => any, initial: any) => any };
declare const overridden: number[] & Reducer;
declare const array: number[];
overridden.reduce(a => a, {} as Dictionary<string, number>);
array.reduce<Dictionary<string, number>>(a => a, {});
function constrained<T, U extends T[]>(items: U) {
  return items.reduce<Dictionary<string, number>>(a => a, {});
}
