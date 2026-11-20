# dx-when-arms

Report `if`/`else if` chains of three or more conditions: `when { }` arms, one per line, read as a table.

| | |
| --- | --- |
| Needs types | no |
| Fix | autofix |
| Rulesets | none |

## Enable

On in every project, for its own `.dx` files (see [Imports](../advanced.md#imports-and-macros)); `rule dx-when-arms off` or `import rules:dx-off` turns it off.

## Examples

Incorrect:

```dx
fn size_name(n) = if n < 10 then "small" else if n < 100 then "medium" else if n < 1000 then "large" else "huge"
```

Correct:

```dx
fn size_name(n) = when {
  n < 10 then "small"
  n < 100 then "medium"
  n < 1000 then "large"
  else then "huge"
}
```

It reports once per chain, at its `if`. The fix writes the arms one per line under the chain's line, bracketing a value that holds an `if` of its own. A chain with a comment inside a condition, or in a macro body, stays reported only.

A chain comparing one value with literals reads best as `match value { "a" then ...; else then ... }`.
