//! Parameter lists and argument counts, for the differential arity check in
//! `review` (#196): a call whose argument count fit a function's old signature and
//! does not fit the new one is a break no diff hunk shows.
//!
//! The defaults read the `parameters` and `arguments` fields most tree-sitter
//! grammars give function and call nodes. A grammar without them yields `None`,
//! which the check reads as "unknown" and never as a mismatch.

use serde::{Deserialize, Serialize};

/// What a definition's parameter list accepts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signature {
    /// The parameter list as written, whitespace collapsed. Compared verbatim to
    /// tell a signature change from a body change.
    pub params: String,
    /// Arguments a call must pass.
    pub min: u32,
    /// Arguments a call may pass; `None` when a rest parameter takes any number.
    pub max: Option<u32>,
}

impl Signature {
    /// Would a call passing `n` arguments satisfy this signature?
    pub fn accepts(&self, n: u32) -> bool {
        n >= self.min && self.max.is_none_or(|max| n <= max)
    }
}

enum Param {
    /// Not an argument a caller passes: a comment, `self`, a `*` separator, a
    /// Ruby block parameter.
    Skip,
    Required(u32),
    Optional,
    Variadic,
}

fn classify(p: tree_sitter::Node, index: usize, src: &[u8]) -> Param {
    let kind = p.kind();
    let text = p.utf8_text(src).unwrap_or("").trim();
    if kind.contains("comment")
        || kind == "self_parameter"
        || kind.contains("separator")
        || kind == "block_parameter"
        // Python passes the receiver implicitly; only the first slot can hold it
        || (index == 0 && (text == "self" || text == "cls"))
    {
        return Param::Skip;
    }
    if ["splat", "rest", "variadic", "spread"]
        .iter()
        .any(|k| kind.contains(k))
        || text.starts_with("...")
        || text.starts_with('*')
    {
        return Param::Variadic;
    }
    // a TypeScript default (`a = 1`) is a required_parameter with a `value`
    if kind.contains("optional")
        || kind.contains("default")
        || p.child_by_field_name("value").is_some()
    {
        return Param::Optional;
    }
    // Go's `a, b int` is one declaration naming two parameters
    let mut cursor = p.walk();
    let names = p.children_by_field_name("name", &mut cursor).count();
    Param::Required(u32::try_from(names.max(1)).unwrap_or(u32::MAX))
}

/// `written` with the formatter's choices taken out: one space between tokens,
/// none inside the brackets, no trailing comma. rustfmt turning a long list into
/// one parameter per line is not a signature change, and was reported as one.
fn layout_free(written: &str) -> String {
    let joined = written.split_whitespace().collect::<Vec<_>>().join(" ");
    let inner = joined
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .map(|s| s.trim().trim_end_matches(',').trim_end());
    match inner {
        Some(inner) => format!("({inner})"),
        None => joined,
    }
}

/// The parameter list of `def`, from its `parameters` field, or the `parameters`
/// of the function a variable is bound to (`const f = (a, b) => …`).
pub fn signature(def: tree_sitter::Node, src: &[u8]) -> Option<Signature> {
    let value = def.child_by_field_name("value");
    let params = def
        .child_by_field_name("parameters")
        .or_else(|| value.and_then(|v| v.child_by_field_name("parameters")));
    let Some(params) = params else {
        // `x => x`: one bare parameter, no list around it
        let single = value.and_then(|v| v.child_by_field_name("parameter"))?;
        return Some(Signature {
            params: single.utf8_text(src).ok()?.to_owned(),
            min: 1,
            max: Some(1),
        });
    };
    let written = params.utf8_text(src).ok()?;
    let mut sig = Signature {
        params: layout_free(written),
        min: 0,
        max: Some(0),
    };
    let mut cursor = params.walk();
    for (i, p) in params.named_children(&mut cursor).enumerate() {
        match classify(p, i, src) {
            Param::Skip => {}
            Param::Required(n) => {
                sig.min += n;
                sig.max = sig.max.map(|m| m + n);
            }
            Param::Optional => sig.max = sig.max.map(|m| m + 1),
            Param::Variadic => sig.max = None,
        }
    }
    Some(sig)
}

/// How many arguments the call around a referenced `name` passes. `None` when
/// the count is unknowable from syntax (a spread or splat argument) or no
/// enclosing call has an `arguments` field.
///
/// The walk stops at the first ancestor with an argument list. If the name sits
/// inside that list it is an argument of an outer call, not the callee, and the
/// outer call's count says nothing about it.
pub fn call_args(name: tree_sitter::Node, src: &[u8]) -> Option<u32> {
    let mut node = name;
    for _ in 0..4 {
        node = node.parent()?;
        let Some(args) = node.child_by_field_name("arguments") else {
            continue;
        };
        if args.start_byte() <= name.start_byte() && name.end_byte() <= args.end_byte() {
            return None;
        }
        let mut cursor = args.walk();
        let mut n = 0u32;
        for a in args.named_children(&mut cursor) {
            let kind = a.kind();
            if kind.contains("comment") {
                continue;
            }
            let text = a.utf8_text(src).unwrap_or("");
            if ["spread", "splat", "variadic", "block_argument"]
                .iter()
                .any(|k| kind.contains(k))
                || text.starts_with("...")
                || text.starts_with('*')
            {
                return None;
            }
            n += 1;
        }
        return Some(n);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(adapter: &dyn crate::LanguageAdapter, src: &str) -> tree_sitter::Tree {
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&adapter.grammar()).unwrap();
        parser.parse(src, None).unwrap()
    }

    fn find<'t>(n: tree_sitter::Node<'t>, kind: &str) -> Option<tree_sitter::Node<'t>> {
        if n.kind() == kind {
            return Some(n);
        }
        let mut cursor = n.walk();
        let children: Vec<_> = n.children(&mut cursor).collect();
        children.into_iter().find_map(|c| find(c, kind))
    }

    #[test]
    fn typescript_defaults_and_rest_set_the_bounds() {
        let a = crate::typescript::Adapter::new();
        let src =
            "function f(a: number, b = 2, ...rest: number[]) {}\nfunction g(a, b?: string) {}\n";
        let tree = parse(&a, src);
        let root = tree.root_node();
        let mut cursor = root.walk();
        let defs: Vec<_> = root.named_children(&mut cursor).collect();
        let f = signature(defs[0], src.as_bytes()).unwrap();
        assert_eq!((f.min, f.max), (1, None));
        let g = signature(defs[1], src.as_bytes()).unwrap();
        assert_eq!((g.min, g.max), (1, Some(2)));
        assert!(g.accepts(2) && !g.accepts(3) && !g.accepts(0));
    }

    #[test]
    fn a_reflowed_parameter_list_reads_the_same() {
        let a = crate::rust::Adapter::new();
        let src = "fn f(root: &Path, base: Option<&str>) {}\n\
                   fn g(\n    root: &Path,\n    base: Option<&str>,\n) {}\n";
        let tree = parse(&a, src);
        let root = tree.root_node();
        let mut cursor = root.walk();
        let defs: Vec<_> = root.named_children(&mut cursor).collect();
        let f = signature(defs[0], src.as_bytes()).unwrap();
        let g = signature(defs[1], src.as_bytes()).unwrap();
        assert_eq!(f.params, "(root: &Path, base: Option<&str>)");
        assert_eq!(g.params, f.params);
    }

    #[test]
    fn python_receiver_is_not_an_argument() {
        let a = crate::python::Adapter::new();
        let src = "class C:\n    def m(self, a, b=1, *, c):\n        pass\n";
        let tree = parse(&a, src);
        let def = find(tree.root_node(), "function_definition").unwrap();
        let sig = signature(def, src.as_bytes()).unwrap();
        assert_eq!((sig.min, sig.max), (2, Some(3)), "{}", sig.params);
    }

    #[test]
    fn call_arguments_are_counted_for_the_callee_only() {
        let a = crate::typescript::Adapter::new();
        let src = "f(g(1, 2), 3);\nh(...xs);\n";
        let tree = parse(&a, src);
        let root = tree.root_node();
        let ident = |text: &str| {
            let at = src.find(text).unwrap();
            root.descendant_for_byte_range(at, at + text.len()).unwrap()
        };
        let b = src.as_bytes();
        assert_eq!(call_args(ident("f"), b), Some(2));
        assert_eq!(call_args(ident("g"), b), Some(2));
        assert_eq!(call_args(ident("h"), b), None, "a spread hides the count");
    }
}
