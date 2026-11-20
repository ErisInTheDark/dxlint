# dx-pipeline-calls

Report collection calls nested inside each other (`count(filter(`, `map(filter(`, `join(map(`, `any(map(`, `first(filter(`): a pipeline reads top to bottom, and `find` is the first item that passes.

| | |
| --- | --- |
| Needs types | no |
| Fix | autofix |
| Rulesets | none |

## Enable

On in every project, for its own `.dx` files (see [Imports](../advanced.md#imports-and-macros)); `rule dx-pipeline-calls off` or `import rules:dx-off` turns it off.

## Examples

Incorrect:

```dx
let readers = count(filter(references, reference => reference.access != "write"))
```

Correct:

```dx
let readers = {
  value references
  filter (reference) reference.access != "write"
  count
}
```

The fix writes the pipeline on one line (`{ value references; filter (reference) ...; count }`), `first(filter(xs, f))` as `find(xs, f)` and `any(map(xs, f))` as `any(xs, f)`. A lambda with several parameters, or one spanning lines, stays reported only.
