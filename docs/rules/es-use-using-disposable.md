# es-use-using-disposable

Reports disposable values stored or discarded without `using` or `await using`. A resource nothing disposes of stays open until something else happens to clean it up.

| | |
| --- | --- |
| Upstream | none |
| Needs types | yes |
| Fix | none |
| Rulesets | none |
| Parity | not measured |

## Enable

```dx
import .ts
rule es-use-using-disposable*
```

## Examples

Incorrect:

```ts
declare function open(): Disposable;
declare function openAsync(): AsyncDisposable;

const file = open();
const remote = openAsync();
open();
```

Correct:

```ts
declare function open(): Disposable;
declare function openAsync(): AsyncDisposable;

using file = open();
await using remote = openAsync();
void open();
```

## Variants

| Rule | Reports |
| --- | --- |
| `es-use-using-disposable:declare` | a `const`, `let` or `var` initialized with a disposable value, on its name |
| `es-use-using-disposable:hold` | an expression statement whose value is disposable |

A value counts as disposable when it has a `[Symbol.dispose]` or `[Symbol.asyncDispose]` member; one with both is reported as asynchronous. A value typed `any` is not reported, nor a method call that returns its receiver (`server.listen()` declared `listen(): this`): the receiver already holds that resource. Neither is a resource made from a callback (`setTimeout(() => ...)`, `setInterval(this.tick)`, a subscription): it lives as long as its events do, and disposing it would cancel them.

`es-use-using-disposable:declare` also leaves out:

- a binding whose value is returned, yielded, passed to a function or `new`, or stored on a member or in an object literal, including through casts, conditionals, arrays, aliases and concise arrow functions, because `using` would dispose a resource that is still live
- a binding read inside a nested function, or handed a callback (`channel.on("data", () => ...)`): the resource is used after its scope ends
- iterators whose dispose comes only from the library's `Disposable` or `AsyncDisposable`, such as what `map.values()` returns

Destructuring a disposable value is reported with its own message: `using` can't bind a pattern, and destructuring drops the resource, so hold it first.

`es-use-using-disposable:hold` leaves out an assignment that stores the value on a member or in a variable left out as above.
