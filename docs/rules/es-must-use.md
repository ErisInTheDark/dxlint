# es-must-use

Reports a statement that drops a value whose type, or a call whose function, is documented `@mustUse`: a failure result, a handle that must be closed, a ticket that must be redeemed. Use the value, return it, or drop it on purpose with `void`.

| | |
| --- | --- |
| Upstream | none (prior art: Rust `#[must_use]`, C++ `[[nodiscard]]`) |
| Needs types | yes |
| Fix | none |
| Rulesets | none |

## Enable

```dx
import .ts
rule es-must-use
```

## Examples

```ts
/** @mustUse a failed load must be shown to the player */
export class Failed {
  constructor(readonly reason: string) {}
}
export function load(id: string): Save | Failed { /* ... */ }

/** @mustUse */
export function reserve(): SlotId | undefined { /* ... */ }
```

Incorrect:

```ts
load(id);
reserve();
await loadLater(id);
ready && load(id);
```

Correct:

```ts
const save = load(id);
void reserve();
return load(id);
take(load(id));
```

## Tags

- On a class or interface: any value that could be an instance of it, or of a class or interface extending it. Type aliases leave no trace in values, so tag the classes or interfaces an alias names.
- On a function or method: its result, when the call selects that signature.
- Text after the tag is added to the message, as Rust's `#[must_use = "..."]` does.

## What counts as dropped

An expression statement's value: both sides of `a, b`, either branch of `c ? a : b`, and the right side of `a && b`, `a || b` and `a ?? b` (the left side is used as the condition). Only calls, `new` and `await` are checked; `await` checks the awaited value.
