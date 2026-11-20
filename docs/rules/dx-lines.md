# dx-lines

Report text split into lines by hand (`split(re_replace(x, "\r\n", "\n"), "\n")`): `lines(x)` splits on any line ending.

| | |
| --- | --- |
| Needs types | no |
| Fix | autofix |
| Rulesets | none |

## Enable

On in every project, for its own `.dx` files (see [Imports](../advanced.md#imports-and-macros)); `rule dx-lines off` or `import rules:dx-off` turns it off.

## Examples

Incorrect:

```dx
let rows = split(re_replace(text, "\r\n", "\n"), "\n")
```

Correct:

```dx
let rows = lines(text)
```
