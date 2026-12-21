//! Requests answered by the language server and hosted servers together:
//! each half's answer, and what the editor gets once both are in.

use std::collections::HashMap;

use serde_json::{json, Value as Json};

use super::features::{Feature, Rule};

/// The key items' `data` carries the server that made them under.
const MADE_BY: &str = "dxlintServer";

/// An editor request waiting on its halves.
pub(crate) struct Join {
    pub editor_id: Json,
    pub feature: &'static Feature,
    pub params: Json,
    /// The language server's own answer, once known.
    pub own: Option<Json>,
    /// Servers to ask (asked at once unless the rule is [`Rule::First`]).
    pub servers: Vec<u32>,
    /// Asks out, by id: the server asked.
    pub asked: HashMap<String, u32>,
    pub theirs: Vec<Json>,
    /// `dxlint/hostedTokens`: the legend of the server whose tokens it
    /// answers, as `{ data, legend }` (the editor lays them over dxlint's).
    pub legend: Option<Json>,
}

pub(crate) enum Step {
    /// Ask these servers now.
    Ask(Vec<u32>),
    /// Answer the editor.
    Done(Json),
    Wait,
}

impl Join {
    /// What to do now that `own` or a server's answer came in.
    pub fn step(&mut self) -> Step {
        let Some(own) = &self.own else { return Step::Wait };
        if self.feature.rule == Rule::First {
            if !own.is_null() { return Step::Done(own.clone()) }
            if self.asked.is_empty() && self.theirs.is_empty() && !self.servers.is_empty() {
                return Step::Ask(std::mem::take(&mut self.servers));
            }
        }
        if !self.asked.is_empty() { return Step::Wait }
        if let Some(legend) = &self.legend {
            let data = self.theirs.iter().find_map(|theirs| theirs.get("data")).cloned().unwrap_or_else(|| json!([]));
            return Step::Done(json!({ "data": data, "legend": legend }));
        }
        Step::Done(joined(self.feature.method, own, &self.theirs))
    }
}

/// The editor's answer from the language server's and the servers' (the
/// first server answering wins where answers can't be joined).
fn joined(method: &str, own: &Json, theirs: &[Json]) -> Json {
    let all = || std::iter::once(own).chain(theirs).filter(|answer| !answer.is_null());
    if method == "textDocument/hover" {
        let shown: Vec<String> = all().filter_map(|hover| hover_text(&hover["contents"])).filter(|text| !text.is_empty()).collect();
        if shown.is_empty() { return Json::Null }
        let range = all().find_map(|hover| hover.get("range").cloned());
        let mut hover = json!({ "contents": { "kind": "markdown", "value": shown.join("\n\n---\n\n") } });
        if let Some(range) = range { hover["range"] = range }
        return hover;
    }
    if all().any(Json::is_array) {
        return Json::Array(all().flat_map(|answer| answer.as_array().cloned().unwrap_or_default()).collect());
    }
    all().next().cloned().unwrap_or(Json::Null)
}

/// A hover's contents as markdown: `MarkupContent`, a `MarkedString` or a list of them.
fn hover_text(contents: &Json) -> Option<String> {
    match contents {
        Json::String(text) => Some(text.clone()),
        Json::Array(parts) => Some(parts.iter().filter_map(hover_text).collect::<Vec<_>>().join("\n\n")),
        Json::Object(part) => match (part.get("language"), part.get("value")) {
            (Some(language), Some(value)) => Some(format!("```{}\n{}\n```", language.as_str().unwrap_or(""), value.as_str().unwrap_or(""))),
            (None, Some(value)) => value.as_str().map(str::to_owned),
            _ => None,
        },
        _ => None,
    }
}

/// Marks the items of `answer` as made by `server`, so their resolve goes
/// back to it.
pub(crate) fn tag(server: u32, answer: &mut Json) {
    let mark = |item: &mut Json| {
        if let Some(item) = item.as_object_mut() {
            let data = item.remove("data");
            let mut made = json!({ MADE_BY: server });
            if let Some(data) = data { made["data"] = data }
            item.insert("data".to_owned(), made);
        }
    };
    match answer {
        Json::Array(items) => items.iter_mut().for_each(mark),
        Json::Object(list) if list.contains_key("items") => list.get_mut("items").and_then(Json::as_array_mut).into_iter().flatten().for_each(mark),
        item @ Json::Object(_) => mark(item),
        _ => {}
    }
}

/// The server that made a resolved item, and the item as it made it.
pub(crate) fn untag(item: &Json) -> Option<(u32, Json)> {
    let server = u32::try_from(item["data"][MADE_BY].as_u64()?).ok()?;
    let mut item = item.clone();
    match item["data"].get("data").cloned() {
        Some(data) => item["data"] = data,
        None => { item.as_object_mut()?.remove("data"); }
    }
    Some((server, item))
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::features::find;

    fn join(method: &str, servers: Vec<u32>) -> Join {
        Join { editor_id: json!(1), feature: find(method).expect("feature"), params: Json::Null, own: None, servers, asked: HashMap::new(), theirs: Vec::new(), legend: None }
    }

    #[test]
    fn dxlint_answers_first_and_a_server_only_when_it_is_unsure() {
        let mut sure = join("textDocument/definition", vec![3]);
        assert!(matches!(sure.step(), Step::Wait));
        sure.own = Some(json!([{ "uri": "a" }]));
        assert!(matches!(sure.step(), Step::Done(answer) if answer == json!([{ "uri": "a" }])), "the server is never asked");
        let mut unsure = join("textDocument/definition", vec![3]);
        unsure.own = Some(Json::Null);
        assert!(matches!(unsure.step(), Step::Ask(servers) if servers == [3]));
        unsure.asked.insert("x".to_owned(), 3);
        assert!(matches!(unsure.step(), Step::Wait));
        unsure.asked.clear();
        unsure.theirs.push(json!([{ "uri": "b" }]));
        assert!(matches!(unsure.step(), Step::Done(answer) if answer == json!([{ "uri": "b" }])));
    }

    #[test]
    fn joined_answers_hold_both_halves() {
        let mut actions = join("textDocument/codeAction", vec![]);
        actions.own = Some(json!([{ "title": "dx" }]));
        actions.theirs.push(json!([{ "title": "ts" }]));
        assert!(matches!(actions.step(), Step::Done(answer) if answer == json!([{ "title": "dx" }, { "title": "ts" }])));
        let mut hover = join("textDocument/hover", vec![]);
        hover.own = Some(json!({ "contents": { "kind": "markdown", "value": "**dxlint**" } }));
        hover.theirs.push(json!({ "contents": [{ "language": "ts", "value": "x: number" }], "range": { "start": 1 } }));
        let Step::Done(answer) = hover.step() else { panic!("done") };
        assert_eq!(answer["contents"]["value"], "**dxlint**\n\n---\n\n```ts\nx: number\n```");
        assert_eq!(answer["range"], json!({ "start": 1 }));
    }

    #[test]
    fn a_resolve_finds_the_server_that_made_the_item_and_its_own_data() {
        let mut answer = json!([{ "title": "a", "data": { "id": 4 } }, { "title": "b" }]);
        tag(2, &mut answer);
        assert_eq!(untag(&answer[0]), Some((2, json!({ "title": "a", "data": { "id": 4 } }))));
        assert_eq!(untag(&answer[1]), Some((2, json!({ "title": "b" }))));
        assert_eq!(untag(&json!({ "title": "dx", "data": { "fixAll": "u" } })), None, "dxlint's own");
        let mut list = json!({ "isIncomplete": false, "items": [{ "label": "x" }] });
        tag(5, &mut list);
        assert_eq!(untag(&list["items"][0]).map(|(server, _)| server), Some(5));
    }
}
