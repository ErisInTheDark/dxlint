# dx-let-equals

Require `=` between a `let`'s name and its value, as `fn` and `option` defaults write it.

| | |
| --- | --- |
| Needs types | no |
| Fix | autofix |
| Rulesets | none |

## Enable

On in every project, for its own `.dx` files (see [Imports](../advanced.md#imports-and-macros)); `rule dx-let-equals off` or `import rules:dx-off` turns it off.

## Examples

Incorrect:

```dx
in ts_call let arguments_count count(argument)
```

Correct:

```dx
in ts_call let arguments_count = count(argument)
```
