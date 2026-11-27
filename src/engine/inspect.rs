//! What dxlint sees at one position of a source file, for writing rules: the
//! layers covering it, the field each sits in, and the native facts of the
//! innermost native node. The language server shows it as a hover.

use std::fmt::Write as _;
use std::path::Path;

use super::frontend::FileInput;
use super::Linter;
use crate::expr::{facts, show};
use crate::grammar::{Tree, ROOT, TEXT};

/// At most this many characters of a node's text are shown.
const SNIPPET: usize = 40;

impl Linter {
    /// Markdown describing the layers at byte `offset`, innermost first;
    /// `None` when the file is not linted at all.
    pub fn inspect(&self, path: &Path, text: &str, offset: usize) -> Option<String> {
        let rel = self.relative(path);
        let lang = self.grammar.lang_for(&rel)?;
        let mut out = String::new();
        // Every overlay: the point is to see everything.
        let overlays = vec![true; self.grammar.matchers.len()];
        let tree = self.grammar.parse_tree_with(lang, text, Some(&overlays), None);
        self.layers_at(&tree, text, offset, &mut out);
        let accepting = self.grammar.native_for(lang);
        if let Some(index) = accepting {
            let front = &self.grammar.natives[index];
            let rel = self.relative(path);
            let options: Vec<_> = self.language_options.values(lang, &rel).collect();
            if let Ok(parsed) = front.frontend.parse(text, &rel, &options, false) {
                let tree = Tree::from_native(front.remap(parsed.nodes), parsed.root);
                let chain = self.layers_at(&tree, text, offset, &mut out);
                if let Some(&node) = chain.first() {
                    let file = front.frontend.file(FileInput {
                        tree: &tree,
                        text,
                        front,
                        path,
                        options: &[],
                        state: parsed.state,
                    });
                    let (lines, memo, reindented) = (crate::line_index::LineIndex::new(text), Default::default(), Default::default());
                    let rel = rel.to_string_lossy();
                    let ctx = self.tree_ctx(lang, &tree, (text, &lines, &rel), &memo, &reindented, Some(&*file));
                    let file = ctx.native_facts()?;
                    let known: Vec<String> = facts::FACTS
                        .iter()
                        .enumerate()
                        .filter_map(|(i, f)| {
                            let v = facts::read(file, i, node);
                            (!matches!(v, crate::expr::Value::Null)).then(|| format!("`{}` = {}", f.name, short(&show(&v))))
                        })
                        .collect();
                    if !known.is_empty() {
                        let _ = write!(out, "\nfacts of `{}`:\n\n- {}\n", self.grammar.matchers[tree.node(node).matcher as usize].name, known.join("\n- "));
                    }
                }
            }
        }
        (!out.is_empty()).then_some(out)
    }

    /// `text`'s parse by `path`'s front end as a layer tree, recovering as
    /// lint reads it; `None` where no front end reads the file.
    pub fn native_tree(&self, path: &Path, text: &str) -> Option<Tree> {
        let rel = self.relative(path);
        let lang = self.grammar.lang_for(&rel)?;
        let front = &self.grammar.natives[self.grammar.native_for(lang)?];
        let options: Vec<_> = self.language_options.values(lang, &rel).collect();
        let parsed = front.frontend.parse(text, &rel, &options, true).ok()?;
        Some(Tree::from_native(front.remap(parsed.nodes), parsed.root))
    }

    /// Lists the layer nodes of `tree` covering `offset`, innermost first;
    /// returns their ids.
    fn layers_at(&self, tree: &Tree, text: &str, offset: usize, out: &mut String) -> Vec<u32> {
        let mut chain = Vec::new();
        let mut at = tree.root;
        'down: loop {
            for e in tree.children(at) {
                let n = tree.node(e.node);
                if (n.start as usize) <= offset && offset < (n.end as usize).max(n.start as usize + 1) {
                    if n.matcher != TEXT {
                        chain.push(e.node);
                    }
                    at = e.node;
                    continue 'down;
                }
            }
            break;
        }
        chain.reverse();
        for &id in &chain {
            let n = tree.node(id);
            if n.matcher == ROOT {
                continue;
            }
            let field = match (tree.label(id), tree.owner(id)) {
                (Some(l), Some(o)) => format!(" — `{}` of `{}`", self.grammar.labels.name(l), self.grammar.matchers[tree.node(o).matcher as usize].name),
                _ => String::new(),
            };
            let name = &self.grammar.matchers[n.matcher as usize].name;
            let _ = writeln!(out, "- `{name}`{field}: `{}`", short(&text[n.start as usize..n.end as usize]));
        }
        chain
    }
}

/// A one-line, shortened text.
fn short(s: &str) -> String {
    let one: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() > SNIPPET {
        format!("{}…", one.chars().take(SNIPPET).collect::<String>())
    } else {
        one.replace('`', "'")
    }
}
