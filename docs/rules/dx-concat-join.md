# dx-concat-join

Report nested `concat` calls: lists join by spread.

| | |
| --- | --- |
| Needs types | no |
| Fix | autofix |
| Rulesets | none |

## Enable

On in every project, for its own `.dx` files (see [Imports](../advanced.md#imports-and-macros)); `rule dx-concat-join off` or `import rules:dx-off` turns it off.

## Examples

Incorrect:

```dx
let sites = concat(concat(ordinary, generics), arguments)
```

Correct:

```dx
let sites = [...ordinary, ...generics, ...arguments]
```

The fix flattens the whole nest into one list literal, spreading each part.
