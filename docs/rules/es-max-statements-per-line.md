# es-max-statements-per-line

Reports lines containing too many statements. Keeping statements on separate lines makes code easier to scan.

| | |
| --- | --- |
| Upstream | [`@stylistic/max-statements-per-line`](https://eslint.style/rules/max-statements-per-line) |
| Needs types | no |
| Fix | none |
| Rulesets | none |
| Parity | 99 / 99 corpus cases |

## Enable

```dx
import .ts
rule es-max-statements-per-line
```

## Examples

Incorrect:

```ts
let first; let second;
```

Correct:

```ts
let first;
let second;
```

## Options

| Option | Type | Default | Meaning |
| --- | --- | --- | --- |
| `max` | `int(1..)` | `1` | Maximum statements on one line. |

```dx
rule es-max-statements-per-line {
  set max 2
}
```

## Differences from upstream

- The upstream `ignoredNodes` option names ESTree node types, so it is written as `.dx` lines dropping statement kinds from the count:

```dx
# ignoredNodes: ["BreakStatement", "ReturnStatement"]
drop group max_statements_counted ts_break
drop group max_statements_counted ts_return
# ExportNamedDeclaration only (every export kind: drop ts_export)
override in ts_export let max_statements_counted_here kind == "default" || operator == "*"
```

Adapted from the [ESLint Stylistic](https://eslint.style/rules/max-statements-per-line) documentation (MIT).
