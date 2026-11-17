# es-no-extra-parens

Reports parentheses that do not affect an expression's meaning. Parentheses needed for precedence or valid syntax are kept.

| | |
| --- | --- |
| Upstream | [`@stylistic/no-extra-parens`](https://eslint.style/rules/no-extra-parens) |
| Needs types | no |
| Fix | autofix |
| Rulesets | none |
| Parity | 1212 / 1212 corpus cases |

## Enable

```dx
import .ts
rule es-no-extra-parens
```

## Examples

Incorrect:

```ts
a = (b * c);
typeof (a);
```

Correct:

```ts
a = b * c;
typeof a;
```

## Options

| Option | Type | Default | Meaning |
| --- | --- | --- | --- |
| `mode` (default option) | `"all"` \| `"functions"` | `"all"` | `"functions"` checks only parentheses around function and arrow expressions (and type assertions). |
| `conditionalAssign` | `boolean` | `true` | Check extra parentheses around assignments in conditions. |
| `ternaryOperandBinaryExpressions` | `boolean` | `true` | Check binary operands of ternary expressions. |
| `nestedBinaryExpressions` | `boolean` | `true` | Check nested binary expressions. |
| `returnAssign` | `boolean` | `true` | Check assignments in return statements. |
| `nestedConditionalExpressions` | `boolean` | `true` | Check nested ternary expressions. |
| `enforceForArrowConditionals` | `boolean` | `true` | Check ternary arrow function bodies. |
| `enforceForSequenceExpressions` | `boolean` | `true` | Check sequence expressions. |
| `enforceForNewInMemberExpressions` | `boolean` | `true` | Check `new` expressions used as member receivers. |
| `enforceForFunctionPrototypeMethods` | `boolean` | `true` | Check function receivers of prototype method calls. |
| `allowParensAfterCommentPattern` | `string` | `""` | Allow parentheses following a comment matching this pattern. |

```dx
rule es-no-extra-parens {
  set nestedBinaryExpressions false
  set allowParensAfterCommentPattern "@type"
}
rule es-no-extra-parens set "functions"
```

## Differences from upstream

The upstream `ignoreJSX`, `allowNodesInSpreadElement` and `ignoredNodes` options pick syntax by ESTree node type, so they are written as `.dx` lines instead:

```dx
# ignoreJSX: "all"
override in structure_parens let no_extra_parens_checked !(structure_parens_inner is (ts_jsx_element, ts_jsx_fragment))
# allowNodesInSpreadElement: { ConditionalExpression: true, LogicalExpression: true }
group no_extra_parens_spread_allowed ts_conditional, ts_logical
```

For `ignoredNodes`, override `no_extra_parens_checked` the same way with a condition on `structure_parens_inner` (the parenthesised expression) or `structure_parens_outer.parent` (what holds the parentheses).

Adapted from the [ESLint Stylistic](https://eslint.style/rules/no-extra-parens) documentation (MIT).
