//! The language seam. Everything language-specific lives here (and in the
//! `.scm` query data files). Adding a language = a new module + a registry line;
//! nothing above `ir` changes. See docs/05-language-support.md.

pub mod arity;
pub mod c;
pub mod cpp;
pub mod cross;
pub mod csharp;
pub mod elixir;
pub mod gdscript;
pub mod gleam;
pub mod go;
pub mod graphql;
pub mod html;
pub mod java;
pub mod kotlin;
pub mod php;
pub mod python;
pub mod resolve_import;
pub mod ruby;
pub mod rust;
pub mod scala;
pub mod sfc;
pub mod spec;
pub mod svelte;
pub mod typescript;
pub mod vue;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Leading-comment extraction shared by the default `LanguageAdapter::doc`.
mod doc_comment {
    /// The run of comment lines directly above `def`, stripped of comment markers
    /// and collapsed to one line. `None` when there is no adjacent comment.
    ///
    /// Adjacency is by row: a comment separated from the definition by a blank line
    /// is a section header or a leftover, not this symbol's doc, so the walk stops
    /// at the first gap. An attribute or decorator between the comment and the
    /// definition (`#[instrument]`, `@Get('/login')`) is seen through, since the doc
    /// sits above it — otherwise every decorated handler, the shape this feature most
    /// targets, would lose its doc. A comment with code before it on its line is a
    /// trailing comment on the statement above, not a doc, so it stops the walk.
    /// Capped so a license header above a top-level symbol cannot bloat the index.
    pub fn preceding(def: tree_sitter::Node, src: &[u8]) -> Option<String> {
        // The captured def is often nested — `export function f` wraps the function
        // in an `export_statement`, a decorated def wraps it with its decorator — so
        // the doc comment is a sibling of the wrapper, not of the def. Climb to that
        // wrapper first, or the walk starts from a node that has no prior sibling.
        let mut anchor = def;
        while let Some(p) = anchor.parent() {
            let same_line = p.start_position().row == def.start_position().row;
            if p.parent().is_some() && (same_line || is_wrapper(p.kind())) {
                anchor = p;
            } else {
                break;
            }
        }
        let mut parts: Vec<String> = Vec::new();
        let mut next_start = anchor.start_position().row;
        let mut cur = anchor.prev_sibling();
        while let Some(n) = cur {
            // a blank-line gap means this sibling is not attached to the definition
            if next_start.saturating_sub(n.end_position().row) > 1 {
                break;
            }
            let kind = n.kind();
            if kind.contains("comment") {
                if !line_leading(n, src) {
                    break; // a trailing comment on the line above, not a doc
                }
                if let Ok(t) = n.utf8_text(src) {
                    parts.push(strip(t));
                }
                next_start = n.start_position().row;
            } else if is_decorator(kind) {
                next_start = n.start_position().row; // see past it to the doc above
            } else {
                break;
            }
            cur = n.prev_sibling();
        }
        if parts.is_empty() {
            return None;
        }
        parts.reverse();
        let joined = parts.join(" ");
        let collapsed = joined.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty() {
            return None;
        }
        Some(collapsed.chars().take(400).collect())
    }

    /// Is `n` the first non-whitespace thing on its line? A comment that is not
    /// (code precedes it) is a trailing comment on that statement, not a doc.
    fn line_leading(n: tree_sitter::Node, src: &[u8]) -> bool {
        let mut i = n.start_byte();
        while i > 0 {
            let b = src[i - 1];
            if b == b'\n' {
                break;
            }
            if !b.is_ascii_whitespace() {
                return false;
            }
            i -= 1;
        }
        true
    }

    /// Attribute/decorator/annotation node kinds — the thing that can legitimately
    /// sit between a doc comment and the definition it documents.
    fn is_decorator(kind: &str) -> bool {
        kind.contains("attribute") || kind.contains("decorator") || kind.contains("annotation")
    }

    /// Node kinds that wrap a definition without being on its own line — a doc
    /// comment attaches above the wrapper, so the walk must start from the wrapper.
    fn is_wrapper(kind: &str) -> bool {
        kind.contains("export") || kind.contains("decorated") || kind.contains("attributed")
    }

    /// Strip line/block comment punctuation without knowing the language: every
    /// grammar's markers are a subset of these.
    fn strip(text: &str) -> String {
        text.lines()
            .map(|line| {
                line.trim()
                    .trim_start_matches("///")
                    .trim_start_matches("//!")
                    .trim_start_matches("//")
                    .trim_start_matches("/**")
                    .trim_start_matches("/*")
                    .trim_end_matches("*/")
                    .trim_start_matches('*')
                    .trim_start_matches('#')
                    .trim()
                    .to_owned()
            })
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Project resolution context: tsconfig `paths`/`baseUrl` aliases and workspace
/// package locations. Discovered once per index and passed to `resolve_import`.
/// Empty by default (relative resolution still works). See docs/05-language-support.md.
#[derive(Debug, Default)]
pub struct Workspace {
    /// Absolute base directory for non-relative `paths` targets (tsconfig baseUrl).
    pub base_url: Option<PathBuf>,
    /// tsconfig `paths`: pattern (e.g. `@app/*`) → replacement targets (`src/*`).
    pub paths: Vec<(String, Vec<String>)>,
    /// Workspace package name → package directory.
    pub packages: HashMap<String, PathBuf>,
    /// Go module path and its root, from `go.mod` (`module github.com/org/app`).
    /// An intra-module import like `github.com/org/app/internal/config` is *local*:
    /// it names a package directory under the root, not a third-party dependency.
    /// Without this the Go adapter treats every self-import as external. See #85.
    pub go_module: Option<(String, PathBuf)>,
    /// Rust crate name (as code spells it, `-` read as `_`) → the crate's directory,
    /// from every `Cargo.toml` under the root, so `use aegis_net::DiskCache` lands
    /// in the workspace crate rather than reading as a third-party dependency.
    pub rust_crates: HashMap<String, PathBuf>,
}

/// A language adapter. Tier 0 = grammar + tags query (required). Tier 1 =
/// imports query + `resolve_import`. Tier 2 = refs query. See docs/05-language-support.md.
pub trait LanguageAdapter: Send + Sync {
    fn id(&self) -> &'static str;
    fn grammar(&self) -> tree_sitter::Language;
    fn file_globs(&self) -> &'static [&'static str];
    /// tags.scm: captures (`@def.function`, `@name`) → IR nodes.
    fn tags_query(&self) -> &'static str;

    /// Does this repo-relative path hold tests? Convention, so it is language
    /// knowledge (`*.test.ts`, `*_test.go`, `test/…`). Default: no.
    ///
    /// A language whose tests live *inside* the file under test answers with
    /// `test_scopes` instead.
    fn is_test_path(&self, _rel_path: &str) -> bool {
        false
    }

    /// Regions of this file that are test-only, for languages where no path can
    /// tell (Rust's `#[cfg(test)] mod tests` sits in the file it tests). Spans, so
    /// nothing language-specific leaves the adapter. Default: none.
    fn test_scopes(&self, _root: tree_sitter::Node, _src: &[u8]) -> Vec<ir::Span> {
        Vec::new()
    }

    /// Facts about a whole file that `is_exported_in` needs for every definition in
    /// it, computed once per file rather than once per definition. Default: none.
    ///
    /// TypeScript's `export { a, b }` list is the case: answering it per definition
    /// rescanned every top-level statement, which made parsing quadratic in a file's
    /// definition count (#128).
    fn export_lists(&self, _root: tree_sitter::Node, _src: &[u8]) -> HashSet<String> {
        HashSet::new()
    }

    /// `is_exported`, given the file's `export_lists`. Default: ignores them.
    fn is_exported_in(
        &self,
        def: tree_sitter::Node,
        src: &[u8],
        _listed: &HashSet<String>,
    ) -> bool {
        self.is_exported(def, src)
    }

    /// Is `def` (named `name`) its module's default export, the one a default
    /// import (`import x from "./m"`) binds to? Default: no.
    fn is_default_export(&self, _def: tree_sitter::Node, _name: &str, _src: &[u8]) -> bool {
        false
    }

    /// Is a definition exported/public? Language-specific (TS `export`, Elixir
    /// `def` vs `defp`, Go capitalization, …). Default: not exported.
    fn is_exported(&self, _def: tree_sitter::Node, _src: &[u8]) -> bool {
        false
    }

    /// Does an *unqualified* call in this language resolve against every
    /// file-scope name in the project, rather than only what the calling file
    /// defines or imports? Default: no.
    ///
    /// Answer `true` only for a language with a single flat namespace for
    /// external linkage — C and C++ are the cases. There, `foo(1)` in one
    /// translation unit binds to the one non-`static` `foo` anywhere in the
    /// program; the linker performs exactly this project-wide name lookup, and
    /// the `#include` that made the prototype visible names a *file*, never the
    /// names inside it. Without this signal a `.h`/`.c` split project gets a
    /// same-file-only call graph (#116).
    ///
    /// Every other language ripple indexes answers `false`, and must: in a
    /// language where names live in modules, classes, or packages, matching a bare
    /// name across the project fabricates edges rather than finding them — the
    /// `Vec::new()` problem that `resolve_qualified` already guards against.
    ///
    /// The resolver still only consults *exported* definitions (`is_exported`),
    /// so a `static` function in another file is correctly unreachable, and it
    /// still splits confidence `1/N` across genuine ambiguity.
    fn bare_calls_resolve_globally(&self) -> bool {
        false
    }

    /// Method names that construct their class (`__init__`, `constructor`). A call
    /// that reaches a class also reaches the one it defines, so impact on a
    /// constructor finds the code that builds instances (#175). Default: none.
    fn constructor_names(&self) -> &'static [&'static str] {
        &[]
    }

    /// Does a bare call see every top-level definition in the calling file's
    /// directory, exported or not? Default: no.
    ///
    /// `true` for Go, where a package is a directory of files sharing one
    /// namespace: `AnalyzeUsage(…)` in `snapshot.go` names the function in
    /// `usage_full.go` with no import at all (#136).
    fn bare_calls_see_package(&self) -> bool {
        false
    }

    /// May a member call whose receiver type is unknown resolve to every project
    /// method of that name (at a split, low confidence)? Default: yes.
    ///
    /// Answer `false` where most receivers are values of types the graph does not
    /// contain, so the guess is nearly always wrong: the call then resolves only
    /// through a typed receiver, `self`, or a module.
    fn member_calls_fall_back_by_name(&self) -> bool {
        true
    }

    /// Which languages can call this one's definitions by name. A call is only ever
    /// resolved by name to a definition in the same family, so a Rust
    /// `client.lookup()` cannot land on a Java fixture's `lookup` (#134).
    ///
    /// Defaults to the adapter's own id. Languages sharing one runtime and calling
    /// each other directly share a family: TypeScript, JavaScript and the files
    /// that embed them; C and C++; the JVM languages.
    fn linkage_family(&self) -> &'static str {
        self.id()
    }

    /// Does an *unqualified* call written inside a member function body mean
    /// `this.m()` — a call on the enclosing class — rather than a free function?
    /// Default: no.
    ///
    /// Answer `true` for a class-based language where a member's own methods are
    /// in scope unqualified: C++, Java, C#, Kotlin, Scala. There, `close()` inside
    /// `~buffered_file()` is `this->close()`, but it is extracted as a plain
    /// `@ref.call` with no receiver, so without this signal it falls to the
    /// bare-name ladder and can bind — confidently — to a same-named method on an
    /// unrelated class (#120, the C++ analogue of #104). The resolver only takes
    /// this path when the enclosing class really does define a method of that
    /// name; anything else falls through to the ordinary ladder, so a top-level
    /// Kotlin function or a C free function is unaffected.
    ///
    /// `false` for a language where an unqualified name is never an implicit
    /// member access — Python and Rust spell it `self.m()`, Go `r.M()`.
    fn bare_call_in_method_is_self_call(&self) -> bool {
        false
    }

    /// Qualified name for a definition (e.g. TS methods → `Class.method` so
    /// same-named methods don't collide). Default: the bare name.
    fn qualified_name(
        &self,
        _kind: ir::NodeKind,
        name: &str,
        _def: tree_sitter::Node,
        _src: &[u8],
    ) -> String {
        name.to_owned()
    }

    /// Leading doc comment for a definition, if any — searchable prose so a task
    /// described in words ("limit login attempts") can reach a symbol whose
    /// identifier shares none of them (`query::locate`). The default collects the
    /// run of comment lines directly above the definition, which covers every
    /// grammar whose comment node kind carries "comment" in its name (TS, Elixir,
    /// Rust, Go, Python, Gleam). Override for languages whose docs are not
    /// preceding comments (a Python docstring, an Elixir `@doc` attribute).
    fn doc(&self, def: tree_sitter::Node, src: &[u8]) -> Option<String> {
        doc_comment::preceding(def, src)
    }

    /// What `def`'s parameter list accepts, for the arity check `review` runs
    /// against a function's base version (#196). The default reads the grammar's
    /// `parameters` field; override for a grammar that spells it otherwise.
    fn signature(&self, def: tree_sitter::Node, src: &[u8]) -> Option<arity::Signature> {
        arity::signature(def, src)
    }

    /// Arguments the call around a referenced `name` passes, or `None` when syntax
    /// cannot tell. The default reads the grammar's `arguments` field.
    fn call_args(&self, name: tree_sitter::Node, src: &[u8]) -> Option<u32> {
        arity::call_args(name, src)
    }

    /// Tier 1: imports.scm capturing `@import.source`, `@import.name`, `@import.default`.
    fn imports_query(&self) -> Option<&'static str> {
        None
    }
    /// Tier 2: refs.scm capturing `@ref.call`, `@ref.member`, `@ref.recv`.
    fn refs_query(&self) -> Option<&'static str> {
        None
    }
    /// Tier 2: bindings.scm capturing `@bind.name` with `@bind.ctor`/`@bind.type`
    /// for local identifier → type resolution of member calls.
    fn bindings_query(&self) -> Option<&'static str> {
        None
    }

    /// Definitions this file contributes that no `tags.scm` capture can produce —
    /// because they have no defining AST node that carries a name. The Svelte/Vue
    /// single-file component is the case: the component *is* the file, named by the
    /// file, so there is nothing in the tree for `@name` to read.
    ///
    /// `module_path` is the file's module-relative path, so the adapter can derive
    /// the component name from the file stem and mint a stable `SymbolId`. Runs on
    /// the host parse only (never inside an embedded region). Default: none, so no
    /// existing adapter changes. See #47.
    fn synthetic_defs(
        &self,
        _module_path: &str,
        _root: tree_sitter::Node,
        _src: &[u8],
    ) -> Vec<ir::Node> {
        Vec::new()
    }

    /// Regions of this file written in another language, as `(adapter id, range)`
    /// in this file's own byte+point coordinates. A single-file component (`.vue`,
    /// `.svelte`, `.html` with inline `<script>`) is a template plus a script block
    /// that is really TypeScript. `parse` re-parses each range with the named
    /// adapter using tree-sitter `included_ranges`, so the region's nodes report
    /// positions in the host file — no span offsetting to get wrong. Default: none,
    /// the file is the one language its extension says. The range must come from a
    /// node of *this* adapter's parse of the file, so its points are already host
    /// coordinates. See #46.
    fn embedded_regions(
        &self,
        _root: tree_sitter::Node,
        _src: &[u8],
    ) -> Vec<(&'static str, tree_sitter::Range)> {
        Vec::new()
    }

    /// Tier 3: extract cross-service facts from the parsed AST (Absinthe fields,
    /// GraphQL operations, TS Document usage, Ecto refs). Runs during the single
    /// index parse; default = none. See `cross::CrossFacts`.
    fn extract_cross(&self, _root: tree_sitter::Node, _src: &[u8]) -> cross::CrossFacts {
        cross::CrossFacts::default()
    }
    /// Resolve a module specifier to a file on disk. Default handles relative
    /// paths; override for a language's own module system (tsconfig, packages).
    fn resolve_import(&self, spec: &str, from_file: &Path, _ws: &Workspace) -> Option<PathBuf> {
        resolve_import::relative(spec, from_file, self.file_globs())
    }

    /// The dependency key of a specifier that resolves *outside* the indexed
    /// roots, or `None` for a specifier that could only be local (a relative
    /// path). This is what lets the resolver mint an `External` node for a bare
    /// import like `urql` or `react-dom/client` (both keyed `react-dom`/`urql`).
    ///
    /// Only called when `resolve_import` returned `None`, so a specifier that
    /// *did* resolve locally (including a tsconfig path alias) never reaches here.
    /// Default `None` — a language with no external binding pass is unchanged.
    fn external_dep_key(&self, _spec: &str) -> Option<String> {
        None
    }

    /// When an import resolved to a file that does not export the imported name,
    /// may the resolver look for the name anywhere under that file's directory?
    /// Default: no, an unexported name is unresolved.
    ///
    /// Answer `true` where `resolve_import` can only find a package's root and the
    /// name usually lives in a submodule re-exported from it: Rust's
    /// `use aegis_net::DiskCache` names `lib.rs`, while `DiskCache` is defined in
    /// `cache.rs` behind a `pub use`. The resolver then binds the exported
    /// definitions of that name under the directory, splitting confidence 1/N.
    fn unexported_import_searches_package(&self) -> bool {
        false
    }
}

/// The GraphQL grammar (for parsing `.gql` operation documents in cross-service linking).
pub fn graphql_language() -> tree_sitter::Language {
    tree_sitter_graphql::LANGUAGE.into()
}

/// The adapter registry. One line per language.
pub fn registry() -> Vec<Box<dyn LanguageAdapter>> {
    vec![
        Box::new(typescript::Adapter::new()),
        Box::new(typescript::Adapter::tsx()),
        Box::new(elixir::Adapter::new()),
        Box::new(graphql::Adapter::new()),
        Box::new(rust::Adapter::new()),
        Box::new(go::Adapter::new()),
        Box::new(gleam::Adapter::new()),
        Box::new(python::Adapter::new()),
        Box::new(html::Adapter::new()),
        Box::new(php::Adapter::new()),
        Box::new(ruby::Adapter::new()),
        Box::new(java::Adapter::new()),
        Box::new(scala::Adapter::new()),
        Box::new(kotlin::Adapter::new()),
        Box::new(csharp::Adapter::new()),
        Box::new(c::Adapter::new()),
        Box::new(cpp::Adapter::new()),
        Box::new(svelte::Adapter::new()),
        Box::new(vue::Adapter::new()),
        Box::new(gdscript::Adapter::new()),
    ]
}

/// Bump when adapter *logic* changes what gets extracted without any `.scm` edit —
/// `embedded_regions`, `extract_cross`, `qualified_name`, `test_scopes`, etc. Query
/// sources and grammar changes are caught automatically by `registry_fingerprint`;
/// this is the escape hatch for the Rust that isn't a query string. See #71.
const EXTRACT_LOGIC_VERSION: u32 = 5;

/// A fingerprint of every adapter's extraction *inputs*: the `.scm` query sources,
/// the grammar identity, and `EXTRACT_LOGIC_VERSION`.
///
/// Folded into the extract-cache key (`parse::extract_cache_key`) so a query,
/// grammar, or adapter-logic change invalidates a warm `.ripple` the same way a
/// struct-shape change does. Without it, editing a `tags.scm` re-uses stale cached
/// extracts until the cache is deleted by hand — the whole point of #71.
pub fn registry_fingerprint() -> String {
    use std::hash::{Hash, Hasher};
    let mut adapters = registry();
    adapters.sort_by_key(|a| a.id());
    let mut h = std::collections::hash_map::DefaultHasher::new();
    EXTRACT_LOGIC_VERSION.hash(&mut h);
    for a in &adapters {
        a.id().hash(&mut h);
        let g = a.grammar();
        g.abi_version().hash(&mut h);
        g.node_kind_count().hash(&mut h);
        a.tags_query().hash(&mut h);
        a.imports_query().unwrap_or("").hash(&mut h);
        a.refs_query().unwrap_or("").hash(&mut h);
        a.bindings_query().unwrap_or("").hash(&mut h);
    }
    format!("{:016x}", h.finish())
}

/// Pick the adapter whose globs match a path, from an existing registry slice.
/// Prefer this in hot loops — it borrows instead of rebuilding the registry.
pub fn adapter_for<'a>(
    registry: &'a [Box<dyn LanguageAdapter>],
    path: &Path,
) -> Option<&'a dyn LanguageAdapter> {
    let name = path.file_name()?.to_str()?;
    registry
        .iter()
        .find(|a| a.file_globs().iter().any(|g| glob_match(g, name)))
        .map(AsRef::as_ref)
}

/// Convenience for one-off lookups (builds a fresh registry). Not for hot loops.
pub fn for_path(path: &Path) -> Option<Box<dyn LanguageAdapter>> {
    let name = path.file_name()?.to_str()?;
    registry()
        .into_iter()
        .find(|a| a.file_globs().iter().any(|g| glob_match(g, name)))
}

/// Minimal `*.ext` suffix matcher — enough for extension globs in v0.
fn glob_match(glob: &str, name: &str) -> bool {
    match glob.strip_prefix('*') {
        Some(suffix) => name.ends_with(suffix),
        None => glob == name,
    }
}

#[cfg(test)]
mod tests {
    /// Two builds of the same adapters must agree, or the extract cache is discarded
    /// on every run and the incremental index stops being incremental.
    #[test]
    fn fingerprint_is_stable_across_calls() {
        assert_eq!(super::registry_fingerprint(), super::registry_fingerprint());
        assert_eq!(super::registry_fingerprint().len(), 16);
    }

    /// `.h` must reach the C++ adapter, not the C one. The convention for C++
    /// headers is overwhelmingly `.h`, and the C grammar cannot parse a
    /// `namespace`/`template` — when C claimed the glob, a C++ header extracted
    /// zero symbols (#119). Registration order decides this, so pin it.
    #[test]
    fn a_dot_h_header_belongs_to_the_cpp_adapter() {
        let reg = super::registry();
        let id = |p: &str| {
            super::adapter_for(&reg, std::path::Path::new(p))
                .map(super::LanguageAdapter::id)
                .unwrap_or("none")
        };
        assert_eq!(id("include/fmt/format.h"), "cpp");
        assert_eq!(id("src/jv.c"), "c");
        assert_eq!(id("src/app.cc"), "cpp");
        assert_eq!(id("src/app.hpp"), "cpp");
    }

    /// The fingerprint must actually fold in the query sources — a build with an
    /// empty tags query hashes differently from the real one. This is the property
    /// #71 turns on: change a `.scm`, change the key, miss the stale cache.
    #[test]
    fn fingerprint_depends_on_query_sources() {
        use std::hash::{Hash, Hasher};
        let real = super::registry_fingerprint();
        // same walk as `registry_fingerprint` but with the tags query blanked, to
        // prove the query text is an input rather than incidental.
        let mut adapters = super::registry();
        adapters.sort_by_key(|a| a.id());
        let mut h = std::collections::hash_map::DefaultHasher::new();
        super::EXTRACT_LOGIC_VERSION.hash(&mut h);
        for a in &adapters {
            a.id().hash(&mut h);
            let g = a.grammar();
            g.abi_version().hash(&mut h);
            g.node_kind_count().hash(&mut h);
            "".hash(&mut h); // tags query blanked
            a.imports_query().unwrap_or("").hash(&mut h);
            a.refs_query().unwrap_or("").hash(&mut h);
            a.bindings_query().unwrap_or("").hash(&mut h);
        }
        assert_ne!(real, format!("{:016x}", h.finish()));
    }
}
