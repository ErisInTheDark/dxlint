# es-no-irregular-whitespace

Reports unusual whitespace characters that are easy to overlook or confuse with ordinary spaces. String literals (unless `skipStrings` is off) and a leading byte-order mark are excluded.

| | |
| --- | --- |
| Upstream | [`no-irregular-whitespace`](https://eslint.org/docs/latest/rules/no-irregular-whitespace) |
| Needs types | no |
| Fix | none |
| Rulesets | `rules:suspicious`, `rules:recommended` |
| Parity | 280 / 280 corpus cases |

## Enable

```dx
import .ts
rule es-no-irregular-whitespace
```

## Examples

The space after `const` in the incorrect example is a literal non-breaking space, U+00A0.

Incorrect:

```ts
const value = 1;
```

Correct:

```ts
const value = 1;
```

## Options

| Option | Type | Default | Meaning |
| --- | --- | --- | --- |
| `skipStrings` | `boolean` | `true` | Allow irregular whitespace inside string literals. |
| `skipComments` | `boolean` | `false` | Allow it inside comments. |
| `skipRegExps` | `boolean` | `false` | Allow it inside regular expression literals. |
| `skipTemplates` | `boolean` | `false` | Allow it inside template literal text. |
| `skipJSXText` | `boolean` | `false` | Allow it inside JSX text. |

```dx
rule es-no-irregular-whitespace {
  set skipComments true
  set skipRegExps true
}
```

## Differences from upstream

- A consecutive run of irregular spaces is reported together.

Adapted from the [ESLint](https://eslint.org/docs/latest/rules/no-irregular-whitespace) documentation (MIT).
