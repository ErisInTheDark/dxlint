//! The editor settings a hosted server is sent (its `settings` sections),
//! and how they answer its `workspace/configuration` asks.

use serde_json::{Map, Value as Json};

/// One section as the editor has it: its defaults, and what is set.
#[derive(Default, Clone)]
pub(crate) struct Section {
    pub defaults: Json,
    pub explicit: Json,
}

/// `over` laid on `under`, objects merged key by key.
fn laid(under: &Json, over: &Json) -> Json {
    match (under, over) {
        (Json::Object(under), Json::Object(over)) => {
            let mut out = under.clone();
            for (key, value) in over {
                let merged = laid(under.get(key).unwrap_or(&Json::Null), value);
                out.insert(key.clone(), merged);
            }
            Json::Object(out)
        }
        (under, Json::Null) => under.clone(),
        (_, over) => over.clone(),
    }
}

/// What a server is sent, by section name. Merged: one value under every
/// section's name, where anything set beats any default, and earlier
/// sections beat later ones.
pub(crate) fn sent(sections: &[String], merged: bool, read: &[Section]) -> Json {
    let section = |i: usize| read.get(i).cloned().unwrap_or_default();
    if !merged {
        return Json::Object(sections.iter().enumerate().map(|(i, name)| (name.clone(), laid(&section(i).defaults, &section(i).explicit))).collect());
    }
    let layer = |explicit: bool| (0..sections.len()).rev().fold(Json::Object(Map::new()), |under, i| {
        let section = section(i);
        laid(&under, if explicit { &section.explicit } else { &section.defaults })
    });
    let all = laid(&layer(false), &layer(true));
    Json::Object(sections.iter().map(|name| (name.clone(), all.clone())).collect())
}

/// The value a `workspace/configuration` item names (`section` or
/// `section.path.in.it`), or none when it isn't one of `sent`'s sections.
pub(crate) fn configured(sent: &Json, item: Option<&str>) -> Option<Json> {
    let item = item?;
    sent.as_object()?.iter().find_map(|(section, value)| {
        if item == section { return Some(value.clone()) }
        let path = item.strip_prefix(section.as_str())?.strip_prefix('.')?;
        path.split('.').try_fold(value, |at, key| at.get(key)).cloned()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn section(defaults: Json, explicit: Json) -> Section {
        Section { defaults, explicit }
    }

    #[test]
    fn merged_sections_let_anything_set_beat_any_default() {
        let sections = ["js/ts".to_owned(), "typescript".to_owned()];
        let read = [
            section(json!({ "format": { "semicolons": "ignore", "indent": 4 } }), json!({})),
            section(json!({ "format": { "semicolons": "insert" } }), json!({ "format": { "semicolons": "remove" } })),
        ];
        let sent = sent(&sections, true, &read);
        assert_eq!(sent["js/ts"], json!({ "format": { "semicolons": "remove", "indent": 4 } }), "a later section's setting beats an earlier one's default");
        assert_eq!(sent["typescript"], sent["js/ts"]);
        let apart = super::sent(&sections, false, &read);
        assert_eq!(apart["js/ts"]["format"]["semicolons"], "ignore");
        assert_eq!(apart["typescript"]["format"]["semicolons"], "remove");
    }

    #[test]
    fn an_item_reads_into_its_section_and_others_fall_through() {
        let sent = json!({ "typescript": { "format": { "indent": 2 } } });
        assert_eq!(configured(&sent, Some("typescript")), Some(json!({ "format": { "indent": 2 } })));
        assert_eq!(configured(&sent, Some("typescript.format.indent")), Some(json!(2)));
        assert_eq!(configured(&sent, Some("typescript.missing")), None, "what it isn't sent, the editor answers");
        assert_eq!(configured(&sent, Some("editor")), None, "not a section it is sent: the editor answers");
        assert_eq!(configured(&sent, Some("typescriptx")), None);
    }
}
