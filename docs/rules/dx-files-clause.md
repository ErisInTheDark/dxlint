# dx-files-clause

Report a rule's `when` that tests the file's extension with `ends_with(file, ".x")`: a `files "*.x"` clause says the same, and other files are skipped before they are parsed.

| | |
| --- | --- |
| Needs types | no |
| Fix | autofix |
| Rulesets | none |

## Enable

On in every project, for its own `.dx` files (see [Imports](../advanced.md#imports-and-macros)); `rule dx-files-clause off` or `import rules:dx-off` turns it off.

## Examples

Incorrect:

```dx
in ts_arrow rule implicit-sugar warn "..." {
  when ends_with(file, ".wts") && count(parameter.nodes) == 1
}
```

Correct:

```dx
in ts_arrow rule implicit-sugar warn "..." {
  files "*.wts"
  when count(parameter.nodes) == 1
}
```

The fix rewrites a rule's own `when` line whose other conditions `&&` joins; a line with `||`, a rule that already has `files`, or a test elsewhere stays reported only.
