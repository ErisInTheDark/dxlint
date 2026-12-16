interface Array<T> { length: number; [n: number]: T; map<U>(callback: (value: T, index: number) => U): U[] }
declare function size(text: string): number;
declare const words: string[];
words.map(((word) => size(word)));
