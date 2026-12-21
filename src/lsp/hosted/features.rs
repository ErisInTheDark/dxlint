//! What the language server says it answers for hosted servers, and how a
//! request is answered when one serves the file: every feature any server
//! could answer is declared at startup (servers start later, once configs
//! load), and a file no server serves gets the feature's empty answer at
//! once. Options fixed at startup are supersets; [`accepts`] narrows them
//! to what each server declared.

use serde_json::{json, Value as Json};

/// How a request on a hosted file is answered.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Rule {
    /// The language server's own answer, else (when it is null) the servers'.
    First,
    /// Both at once, joined.
    Together,
    /// Only the servers'.
    Theirs,
}

/// What a request gets when nothing answers it.
#[derive(Clone, Copy)]
pub(crate) enum Empty {
    Null,
    List,
    /// A pull diagnostics report with no items.
    Report,
    /// A resolve: the item as it was sent.
    Same,
}

impl Empty {
    pub(crate) fn of(self, params: &Json) -> Json {
        match self {
            Empty::Null => Json::Null,
            Empty::List => json!([]),
            Empty::Report => json!({ "kind": "full", "items": [] }),
            Empty::Same => params.clone(),
        }
    }
}

pub(crate) struct Feature {
    pub method: &'static str,
    /// The server capability saying it answers this method.
    pub capability: &'static str,
    pub rule: Rule,
    pub empty: Empty,
    /// Items it answers carry `data` a resolve needs back: tagged with the
    /// server that made them.
    pub tagged: bool,
    /// A resolve of items such a method answered: it goes back to the server
    /// that made the item.
    pub resolves: bool,
    /// Not about one document: every server declaring it is asked.
    pub workspace: bool,
}

const fn feature(method: &'static str, capability: &'static str, rule: Rule, empty: Empty) -> Feature {
    Feature { method, capability, rule, empty, tagged: false, resolves: false, workspace: false }
}

const fn tagged(feature: Feature) -> Feature {
    Feature { tagged: true, ..feature }
}

const fn resolve(method: &'static str, capability: &'static str) -> Feature {
    Feature { resolves: true, tagged: true, ..feature(method, capability, Rule::Theirs, Empty::Same) }
}

const fn workspace(feature: Feature) -> Feature {
    Feature { workspace: true, ..feature }
}

/// Semantic tokens a server colours a file dxlint doesn't colour with
/// (registered per server with its legend, as no legend is known at startup).
pub(crate) const SEMANTIC_TOKENS: [&str; 2] = ["textDocument/semanticTokens/full", "textDocument/semanticTokens/range"];

pub(crate) const FEATURES: &[Feature] = &[
    feature("textDocument/definition", "definitionProvider", Rule::First, Empty::Null),
    feature("textDocument/references", "referencesProvider", Rule::First, Empty::Null),
    feature("textDocument/formatting", "documentFormattingProvider", Rule::First, Empty::Null),
    feature("textDocument/documentSymbol", "documentSymbolProvider", Rule::First, Empty::Null),
    tagged(feature("textDocument/completion", "completionProvider", Rule::First, Empty::Null)),
    tagged(feature("textDocument/codeAction", "codeActionProvider", Rule::Together, Empty::List)),
    tagged(feature("textDocument/codeLens", "codeLensProvider", Rule::Together, Empty::List)),
    tagged(feature("textDocument/inlayHint", "inlayHintProvider", Rule::Together, Empty::List)),
    feature("textDocument/hover", "hoverProvider", Rule::Together, Empty::Null),
    resolve("codeAction/resolve", "codeActionProvider"),
    resolve("codeLens/resolve", "codeLensProvider"),
    resolve("inlayHint/resolve", "inlayHintProvider"),
    resolve("completionItem/resolve", "completionProvider"),
    resolve("documentLink/resolve", "documentLinkProvider"),
    resolve("workspaceSymbol/resolve", "workspaceSymbolProvider"),
    feature("textDocument/signatureHelp", "signatureHelpProvider", Rule::Theirs, Empty::Null),
    feature("textDocument/declaration", "declarationProvider", Rule::Theirs, Empty::Null),
    feature("textDocument/typeDefinition", "typeDefinitionProvider", Rule::Theirs, Empty::Null),
    feature("textDocument/implementation", "implementationProvider", Rule::Theirs, Empty::Null),
    feature("textDocument/documentHighlight", "documentHighlightProvider", Rule::Theirs, Empty::Null),
    tagged(feature("textDocument/documentLink", "documentLinkProvider", Rule::Theirs, Empty::Null)),
    feature("textDocument/documentColor", "colorProvider", Rule::Theirs, Empty::List),
    feature("textDocument/colorPresentation", "colorProvider", Rule::Theirs, Empty::List),
    feature("textDocument/rangeFormatting", "documentRangeFormattingProvider", Rule::Theirs, Empty::Null),
    feature("textDocument/onTypeFormatting", "documentOnTypeFormattingProvider", Rule::Theirs, Empty::Null),
    feature("textDocument/rename", "renameProvider", Rule::Theirs, Empty::Null),
    feature("textDocument/prepareRename", "renameProvider", Rule::Theirs, Empty::Null),
    feature("textDocument/foldingRange", "foldingRangeProvider", Rule::Theirs, Empty::Null),
    feature("textDocument/selectionRange", "selectionRangeProvider", Rule::Theirs, Empty::Null),
    feature("textDocument/linkedEditingRange", "linkedEditingRangeProvider", Rule::Theirs, Empty::Null),
    feature("textDocument/prepareCallHierarchy", "callHierarchyProvider", Rule::Theirs, Empty::Null),
    feature("callHierarchy/incomingCalls", "callHierarchyProvider", Rule::Theirs, Empty::Null),
    feature("callHierarchy/outgoingCalls", "callHierarchyProvider", Rule::Theirs, Empty::Null),
    feature("textDocument/prepareTypeHierarchy", "typeHierarchyProvider", Rule::Theirs, Empty::Null),
    feature("typeHierarchy/supertypes", "typeHierarchyProvider", Rule::Theirs, Empty::Null),
    feature("typeHierarchy/subtypes", "typeHierarchyProvider", Rule::Theirs, Empty::Null),
    feature("textDocument/diagnostic", "diagnosticProvider", Rule::Theirs, Empty::Report),
    feature(SEMANTIC_TOKENS[0], "semanticTokensProvider", Rule::Theirs, Empty::Null),
    feature(SEMANTIC_TOKENS[1], "semanticTokensProvider", Rule::Theirs, Empty::Null),
    workspace(tagged(feature("workspace/symbol", "workspaceSymbolProvider", Rule::Theirs, Empty::List))),
    workspace(feature("workspace/willRenameFiles", "workspace", Rule::Theirs, Empty::Null)),
];

pub(crate) fn find(method: &str) -> Option<&'static Feature> {
    FEATURES.iter().find(|feature| feature.method == method)
}

/// Every ASCII punctuation character, and space: what any server may name
/// as a trigger character. A server is asked only for its own ([`accepts`]).
const TRIGGERS: &str = "!\"#$%&'()*+,-./:;<=>?@[\\]^_`{|}~ ";

fn characters(of: &str) -> Vec<String> {
    of.chars().map(String::from).collect()
}

/// The language server's own capabilities with every hosted feature added.
pub(crate) fn capabilities(mut own: Json) -> Json {
    let triggers = characters(TRIGGERS);
    let mut completion: Vec<String> = own["completionProvider"]["triggerCharacters"].as_array().into_iter().flatten().filter_map(Json::as_str).map(str::to_owned).collect();
    completion.extend(triggers.iter().filter(|t| !completion.contains(t)).cloned().collect::<Vec<_>>());
    own["completionProvider"] = json!({ "triggerCharacters": completion, "resolveProvider": true });
    let mut kinds: Vec<Json> = own["codeActionProvider"]["codeActionKinds"].as_array().cloned().unwrap_or_default();
    kinds.extend([json!("refactor"), json!("source")]);
    own["codeActionProvider"] = json!({ "codeActionKinds": kinds, "resolveProvider": true });
    own["codeLensProvider"] = json!({ "resolveProvider": true });
    own["inlayHintProvider"] = json!({ "resolveProvider": true });
    let added = json!({
        "signatureHelpProvider": { "triggerCharacters": triggers, "retriggerCharacters": triggers },
        "declarationProvider": true,
        "typeDefinitionProvider": true,
        "implementationProvider": true,
        "documentHighlightProvider": true,
        "documentLinkProvider": { "resolveProvider": true },
        "colorProvider": true,
        "documentRangeFormattingProvider": true,
        "documentOnTypeFormattingProvider": { "firstTriggerCharacter": "\n", "moreTriggerCharacter": triggers },
        "renameProvider": { "prepareProvider": true },
        "foldingRangeProvider": true,
        "selectionRangeProvider": true,
        "linkedEditingRangeProvider": true,
        "callHierarchyProvider": true,
        "typeHierarchyProvider": true,
        "diagnosticProvider": { "identifier": "dxlint-hosted", "interFileDependencies": true, "workspaceDiagnostics": false },
        "workspaceSymbolProvider": { "resolveProvider": true },
    });
    for (key, value) in added.as_object().expect("object") {
        own[key] = value.clone();
    }
    own["workspace"]["fileOperations"]["willRename"] = json!({ "filters": [{ "scheme": "file", "pattern": { "glob": "**/*" } }] });
    own
}

/// Whether a server with `capabilities` takes `feature`'s request with
/// `params`: it declares the feature, and the request falls within what it
/// declared (its trigger characters, its code action kinds).
pub(crate) fn accepts(feature: &Feature, capabilities: &Json, params: &Json) -> bool {
    let declared = if feature.capability == "workspace" {
        &capabilities["workspace"]["fileOperations"]["willRename"]
    } else {
        &capabilities[feature.capability]
    };
    if declared.is_null() || *declared == Json::Bool(false) { return false }
    let listed = |list: &Json, item: &str| list.as_array().is_some_and(|list| list.iter().any(|t| t == item));
    match feature.method {
        "textDocument/completion" if params["context"]["triggerKind"] == 2 => {
            params["context"]["triggerCharacter"].as_str().is_some_and(|ch| listed(&declared["triggerCharacters"], ch))
        }
        "textDocument/signatureHelp" if params["context"]["triggerKind"] == 2 => {
            params["context"]["triggerCharacter"].as_str().is_some_and(|ch| listed(&declared["triggerCharacters"], ch) || listed(&declared["retriggerCharacters"], ch))
        }
        "textDocument/onTypeFormatting" => {
            params["ch"].as_str().is_some_and(|ch| declared["firstTriggerCharacter"] == ch || listed(&declared["moreTriggerCharacter"], ch))
        }
        "textDocument/codeAction" => {
            let only: Vec<&str> = params["context"]["only"].as_array().into_iter().flatten().filter_map(Json::as_str).collect();
            let Some(kinds) = declared["codeActionKinds"].as_array() else { return true };
            let within = |a: &str, b: &str| a == b || a.starts_with(&format!("{b}."));
            only.is_empty() || only.iter().any(|asked| kinds.iter().filter_map(Json::as_str).any(|kind| within(kind, asked) || within(asked, kind)))
        }
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typescript() -> Json {
        json!({
            "completionProvider": { "triggerCharacters": [".", "@"] },
            "signatureHelpProvider": { "triggerCharacters": ["("], "retriggerCharacters": [")"] },
            "codeActionProvider": { "codeActionKinds": ["quickfix", "source.fixAll.ts", "source.organizeImports.ts"] },
            "documentOnTypeFormattingProvider": { "firstTriggerCharacter": "{", "moreTriggerCharacter": [";"] },
            "renameProvider": true,
        })
    }

    #[test]
    fn a_server_is_asked_only_within_what_it_declared() {
        let ts = typescript();
        let completion = find("textDocument/completion").expect("feature");
        assert!(accepts(completion, &ts, &json!({ "context": { "triggerKind": 2, "triggerCharacter": "@" } })));
        assert!(!accepts(completion, &ts, &json!({ "context": { "triggerKind": 2, "triggerCharacter": "(" } })), "a trigger only another server named");
        assert!(accepts(completion, &ts, &json!({ "context": { "triggerKind": 1 } })), "asked for by hand");
        let actions = find("textDocument/codeAction").expect("feature");
        assert!(!accepts(actions, &ts, &json!({ "context": { "only": ["source.fixAll.dx"] } })), "saving with dxlint's fix-all never waits on it");
        assert!(accepts(actions, &ts, &json!({ "context": { "only": ["source.fixAll"] } })), "a broader kind covers its own");
        assert!(accepts(actions, &ts, &json!({ "context": {} })));
        let typing = find("textDocument/onTypeFormatting").expect("feature");
        assert!(accepts(typing, &ts, &json!({ "ch": ";" })));
        assert!(!accepts(typing, &ts, &json!({ "ch": "\n" })));
        assert!(!accepts(find("textDocument/foldingRange").expect("feature"), &ts, &json!({})), "a feature it doesn't declare");
    }

    #[test]
    fn declared_options_cover_every_servers() {
        let declared = capabilities(json!({
            "completionProvider": { "triggerCharacters": ["."] }, "codeActionProvider": { "codeActionKinds": ["quickfix"] },
            "definitionProvider": true, "referencesProvider": true, "documentFormattingProvider": true, "documentSymbolProvider": true, "hoverProvider": true,
        }));
        let ts = typescript();
        for ch in ts["completionProvider"]["triggerCharacters"].as_array().expect("list") {
            assert!(declared["completionProvider"]["triggerCharacters"].as_array().expect("list").contains(ch), "{ch}");
        }
        for feature in FEATURES.iter().filter(|feature| feature.capability != "workspace" && !SEMANTIC_TOKENS.contains(&feature.method)) {
            assert!(!declared[feature.capability].is_null(), "{} is declared", feature.method);
        }
    }
}
