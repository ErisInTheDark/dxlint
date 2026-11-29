# dx-count-null

Report `count([...x])`: `count` already counts null as 0 and a single value as 1.

| | |
| --- | --- |
| Needs types | no |
| Fix | autofix |
| Rulesets | none |

## Enable

On in every project, for its own `.dx` files (see [Imports](../advanced.md#imports-and-macros)); `rule dx-count-null off` or `import rules:dx-off` turns it off.

## Examples

Incorrect:

```dx
let statements = count([...body])
```

Correct:

```dx
let statements = count(body)
```
