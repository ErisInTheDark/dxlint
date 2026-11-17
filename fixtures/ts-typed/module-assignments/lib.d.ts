interface Function {}
interface Object {}
interface String {}
interface Number {}
interface Boolean {}
interface IArguments {}
interface RegExp {}
interface Array<T> { length: number; [n: number]: T }
interface ReadonlyArray<T> { readonly length: number; readonly [n: number]: T }
interface TemplateStringsArray extends ReadonlyArray<string> { readonly raw: readonly string[] }
