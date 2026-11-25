// Semantic token data (LSP's encoding: five numbers a token, positions
// relative to the previous one) and how other servers' tokens join dxlint's.

function decode(data) {
  const tokens = [];
  let line = 0, character = 0;
  for (let i = 0; i + 4 < data.length; i += 5) {
    line += data[i];
    character = data[i] === 0 ? character + data[i + 1] : data[i + 1];
    tokens.push({ line, character, length: data[i + 2], type: data[i + 3], modifiers: data[i + 4] });
  }
  return tokens;
}

// Absolute tokens, sorted, as token data.
function encode(tokens) {
  const data = [];
  let line = 0, character = 0;
  for (const token of tokens) {
    data.push(token.line - line, token.line === line ? token.character - character : token.character, token.length, token.type, token.modifiers);
    line = token.line;
    character = token.character;
  }
  return data;
}

const byPosition = (a, b) => a.line - b.line || a.character - b.character;

// Standard token types as the TextMate scopes VS Code itself falls back to
// for them, in dxlint's legend (scopes with `-` for `.`). dxlint's scope
// types carry a `source` root that themes' "inside code" rules match;
// standard types reach no such rule, so tokens passed through use these.
const STANDARD_AS_SCOPES = {
  namespace: "entity-name-namespace",
  class: "entity-name-type-class",
  enum: "entity-name-type",
  interface: "entity-name-type",
  struct: "entity-name-type",
  type: "entity-name-type",
  typeParameter: "entity-name-type",
  parameter: "variable-parameter",
  variable: "variable-other",
  property: "variable-other-property",
  event: "variable-other-property",
  enumMember: "variable-other-constant",
  function: "entity-name-function",
  method: "entity-name-function",
  macro: "entity-name-function",
  decorator: "entity-name-function",
  keyword: "keyword-other",
  modifier: "storage-modifier",
  comment: "comment-line",
  string: "string-quoted",
  number: "constant-numeric",
  regexp: "string-regexp",
  operator: "keyword-operator",
};
// A readonly variable or property reads as a constant, as in VS Code's own fallback.
const READONLY_AS_SCOPES = { variable: "variable-other-constant" };

// Another server's tokens (`data` over its `legend`: `{ tokenTypes,
// tokenModifiers }`) as absolute tokens of `tokenTypes` (dxlint's legend),
// without modifiers; types with no place there are left out.
function translate(data, legend, tokenTypes) {
  const readonlyAt = legend.tokenModifiers.indexOf("readonly");
  const readonly = readonlyAt < 0 ? 0 : 1 << readonlyAt;
  return decode(data).flatMap((token) => {
    const name = legend.tokenTypes[token.type];
    const scope = (token.modifiers & readonly && READONLY_AS_SCOPES[name]) || STANDARD_AS_SCOPES[name] || name;
    const type = tokenTypes.indexOf(scope);
    return type < 0 ? [] : [{ ...token, type, modifiers: 0 }];
  });
}

// dxlint's token data with `theirs` (absolute tokens of the same legend)
// added: where both colour the same text, theirs win (names a server
// resolved, where dxlint knows only syntax).
function merge(ours, theirs) {
  if (!theirs.length) {
    return ours;
  }
  const lines = new Map();
  for (const token of theirs) {
    const line = lines.get(token.line);
    line ? line.push(token) : lines.set(token.line, [token]);
  }
  const overlaps = (a, b) => a.character < b.character + b.length && b.character < a.character + a.length;
  const kept = decode(ours).filter((token) => !(lines.get(token.line) ?? []).some((other) => overlaps(token, other)));
  return encode([...theirs, ...kept].sort(byPosition));
}

module.exports = { decode, encode, translate, merge };
