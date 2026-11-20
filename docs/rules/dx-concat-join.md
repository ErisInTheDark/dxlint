# dx-concat-join

Report nested `concat` calls: lists join side by side.

| | |
| --- | --- |
| Needs types | no |
| Fix | none |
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
let sites = ordinary generics arguments
```
