//! Cross-file resolution: walk a project, extract each file, then link imports
//! and calls (bare + member) into an IR node/edge set. See docs/v0-plan.md.
//!
//! Three phases: `discover` (parse every file), `index_defs` (build lookup
//! tables), `link` (resolve imports + calls). M2 member-call resolution is
//! shallow-but-honest (no full type inference): `this.` / `new X().` / typed-
//! `ident.` resolve to a class method; otherwise all methods of that name
//! become candidate edges at confidence 1/N.

use anyhow::{Context, Result};
use ir::{Dangling, DanglingKind, Edge, EdgeKind, EdgeSource, Node, NodeKind, Span, SymbolId};
use lang::LanguageAdapter;
use parse::{CachedFile, Queries, Receiver, RefKind, RefRec};
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

mod crossservice;
mod routes;
mod testlink;
mod workspace;

use workspace::Workspaces;

pub use crossservice::{link_cross_service, CrossEdges};
pub use routes::{Quality, RouteIndex};
pub use testlink::{link_tests, mark_tests, TestScopes};

/// Directories that hold code nobody is going to change in this repo:
/// dependencies, build output, and tool caches. Indexing them is not just waste —
/// it drowns the graph. On a real Elixir umbrella, `deps/` held 2176 source files
/// against 762 of the project's own, so three quarters of the call graph belonged
/// to third-party libraries.
///
/// Matched by directory name, not gitignore rules: generated sources that a repo
/// ignores (GraphQL documents, protobuf output) are exactly the code cross-service
/// resolution depends on, so "ignored by git" is the wrong test.
const IGNORED_DIRS: &[&str] = &[
    // dependencies
    "node_modules",
    "deps",
    "vendor",
    "site-packages",
    ".venv",
    "venv",
    // build output
    "_build",
    "dist",
    "build",
    "out",
    "target",
    ".next",
    // caches, tooling, coverage
    "__pycache__",
    ".mypy_cache",
    ".pytest_cache",
    ".tox",
    "coverage",
    "cover",
    ".git",
    ".ripple",
    ".dexter",
    ".elixir_ls",
    ".lexical",
    ".expert",
    ".bsp",
    ".claude",
];

// Edge confidences, ordered by how much syntax pins the target (see docs/06).
const CONF_IMPORT: f32 = 0.95; // resolved import → exported symbol
const CONF_LOCAL_CALL: f32 = 0.95; // call to an in-scope local/imported def
const CONF_KNOWN_RECEIVER: f32 = 0.9; // this.m() / new X().m() → X.m
const CONF_TYPED_RECEIVER: f32 = 0.85; // typed param x: X → x.m() → X.m
const CONF_CANDIDATE: f32 = 0.6; // by-name member fallback (before the 1/N split)
const CONF_QUALIFIED_OWNER: f32 = 0.9; // `Client::new()` → a `new` defined on `Client`
const CONF_QUALIFIED_NAME: f32 = 0.75; // `resolve::link()` → a `link` defined elsewhere
                                       // how sure a dangling record is that the name is missing, not merely unmodelled
const DANGLING_PLAIN: f32 = 0.9; // the target defines things and re-exports nothing
const DANGLING_BARREL: f32 = 0.6; // the target re-exports: a chain may hide the name
const DANGLING_PACKAGE: f32 = 0.5; // the adapter searches packages (`pub use` is unmodelled)
const DANGLING_MEMBER: f32 = 0.8; // `ns.f()` on a namespace import with no `f`
/// A bare call matched against the whole project's file-scope names, in a language
/// whose adapter says unqualified calls resolve globally (C/C++ external linkage —
/// see `LanguageAdapter::bare_calls_resolve_globally`). Priced below
/// `CONF_LOCAL_CALL`: the language guarantees the linker picks *a* definition of
/// this name, but ripple runs no preprocessor, so it cannot confirm the
/// declaration was visible at the call site, and it cannot see which translation
/// units are actually linked together. Above `CONF_QUALIFIED_NAME` because that
/// one is a guess from a path segment, while this is the language's own lookup
/// rule. Genuine ambiguity is still divided `1/N` by the caller.
const CONF_GLOBAL_LINKAGE: f32 = 0.8;
/// Above this many same-named candidates for a path call, the answer is noise
/// rather than a blast radius (`Vec::new`-style names match everywhere).
const MAX_PATH_CANDIDATES: usize = 4;

pub struct BuildResult {
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
    /// References whose in-repo target does not define the name (#195).
    pub dangling: Vec<Dangling>,
    pub files_indexed: usize,
}

/// Per-run change accounting (vs the previous index's cache).
#[derive(Debug, Default, Clone, Copy)]
pub struct IndexStats {
    pub added: usize,
    pub changed: usize,
    pub unchanged: usize,
    pub removed: usize,
}

/// Full incremental result: the graph, the per-file cache to persist, and stats.
pub struct Indexed {
    pub result: BuildResult,
    pub files: Vec<CachedFile>,
    /// (tag, canonical root) per indexed root — for per-root git overlay.
    pub roots: Vec<(String, PathBuf)>,
    pub stats: IndexStats,
}

/// Build from scratch (no cache), single root.
pub fn build(root: &Path) -> Result<BuildResult> {
    Ok(build_incremental(std::slice::from_ref(&root.to_path_buf()), &HashMap::new())?.result)
}

/// Build one or more roots into a single graph, reusing `cached` per-file
/// extracts (unchanged files skip the parse).
///
/// Discovery is per root (its own tag, its own relative paths); resolution is not.
/// One `index_defs`/`link` pass over every file is what lets an import name a
/// package that lives in another indexed repo — the frontend's
/// `import "@org/api-client"` landing on the backend's source. What stays inside a
/// root is name-guessed resolution (see `DefIndex`) and tsconfig context (see
/// `Workspaces`), so adding a second repo cannot change the first one's edges.
///
/// Module paths are namespaced by the per-root tag, so same-relative-path files in
/// different repos don't collide on SymbolId. See docs/08-roadmap.md.
pub fn build_incremental(
    roots: &[PathBuf],
    cached: &HashMap<String, CachedFile>,
) -> Result<Indexed> {
    let registry = lang::registry();
    // compile queries once, shared across all roots + rayon threads
    let queries: HashMap<&str, Queries> = ir::timing::step("compile_queries", || {
        registry
            .iter()
            .map(|a| Ok((a.id(), Queries::compile(a.as_ref())?)))
            .collect::<Result<_>>()
    })?;

    let single = roots.len() == 1;
    let mut tags = HashMap::new();
    let mut all_files: Vec<CachedFile> = Vec::new();
    // which root each file in `all_files` came from, same order
    let mut file_root: Vec<usize> = Vec::new();
    let mut used_roots: Vec<(String, PathBuf)> = Vec::new();
    let mut stats = IndexStats::default();
    // dedup files across roots (a root nested inside another would double-index)
    let mut seen_canon: HashSet<PathBuf> = HashSet::new();

    let canonical: Vec<PathBuf> = roots
        .iter()
        .map(|root| {
            root.canonicalize()
                .with_context(|| format!("cannot access {}", root.display()))
        })
        .collect::<Result<_>>()?;
    for root in &canonical {
        let tag = if single {
            String::new()
        } else {
            unique_tag(root, &mut tags)
        };
        used_roots.push((tag, root.clone()));
    }

    // Discover deepest root first, so a root nested inside another claims its own
    // files. `seen_canon` gives a file to whoever reaches it first, and doing that
    // in argv order made `index /repo /repo/api` and `index /repo/api /repo` produce
    // different module paths — and therefore different SymbolIds — for the same
    // file. Tags and reporting keep the order the caller gave.
    let mut order: Vec<usize> = (0..canonical.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(canonical[i].as_os_str().len()));

    let mut per_root: Vec<Vec<CachedFile>> = vec![Vec::new(); canonical.len()];
    let discover_span = ir::timing::start("discover+parse");
    let mut discovered = 0usize;
    for &i in &order {
        let (files, s) = discover(
            &canonical[i],
            &used_roots[i].0,
            &registry,
            &queries,
            cached,
            &mut seen_canon,
        )?;
        stats.added += s.added;
        stats.changed += s.changed;
        stats.unchanged += s.unchanged;
        discovered += files.len();
        per_root[i] = files;
    }
    discover_span.stop(discovered);
    // reassembled in the caller's order, so file order — and therefore edge order —
    // does not depend on how deep the roots happen to be
    for (i, files) in per_root.into_iter().enumerate() {
        file_root.extend(std::iter::repeat_n(i, files.len()));
        all_files.extend(files);
    }

    let ws = ir::timing::step("discover_workspaces", || {
        Workspaces::discover_all(&used_roots)
    });
    let idx_span = ir::timing::start("index_defs");
    let file_family: Vec<&'static str> = all_files
        .iter()
        .map(|f| lang::adapter_for(&registry, &f.canonical).map_or("", |a| a.linkage_family()))
        .collect();
    let (index, mut nodes) = index_defs(&all_files, &file_root, &file_family);
    idx_span.stop(nodes.len());

    let link_span = ir::timing::start("link");
    let (edges, external_nodes, dangling) = link(&all_files, &file_root, &index, &registry, &ws);
    link_span.stop(edges.len());
    // external-import binding mints nodes for out-of-root symbols during `link`
    nodes.extend(external_nodes);

    // removed = cached entries no longer present in any root
    let seen: HashSet<&str> = all_files.iter().map(|f| f.module_path.as_str()).collect();
    stats.removed = cached.keys().filter(|k| !seen.contains(k.as_str())).count();

    Ok(Indexed {
        result: BuildResult {
            files_indexed: all_files.len(),
            nodes,
            edges,
            dangling,
        },
        files: all_files,
        roots: used_roots,
        stats,
    })
}

/// Namespace a repo-relative path by its root tag (empty tag = no prefix).
pub fn namespace(tag: &str, rel: &str) -> String {
    if tag.is_empty() {
        rel.to_owned()
    } else {
        format!("{tag}/{rel}")
    }
}

/// A unique, stable tag for a root (its dir name, de-duped with a suffix).
fn unique_tag(root: &Path, seen: &mut HashMap<String, u32>) -> String {
    let base = root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("repo")
        .to_owned();
    let n = seen.entry(base.clone()).or_insert(0);
    *n += 1;
    if *n == 1 {
        base
    } else {
        format!("{base}~{n}")
    }
}

/// Phase 1 (per root): find supported files; reuse cached extract on hash match,
/// else re-parse in parallel. `module_path` is namespaced by `tag`.
fn discover(
    root: &Path,
    tag: &str,
    registry: &[Box<dyn LanguageAdapter>],
    queries: &HashMap<&str, Queries>,
    cached: &HashMap<String, CachedFile>,
    seen_canon: &mut HashSet<PathBuf>,
) -> Result<(Vec<CachedFile>, IndexStats)> {
    let specs = lang::spec::registry();
    let mut candidates: Vec<(PathBuf, String)> = Vec::new();
    // files that carry boundary facts without being code (an OpenAPI document).
    // Kept apart from `candidates`: they have no grammar, so nothing below the
    // cross facts applies to them — no defs, no refs, no adapter.
    let mut spec_files: Vec<(PathBuf, String)> = Vec::new();
    for entry in walk(root) {
        let entry = entry?;
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let path = entry.path();
        let is_code = lang::adapter_for(registry, path).is_some();
        let is_spec = !is_code && lang::spec::detector_for(&specs, path).is_some();
        if !is_code && !is_spec {
            continue;
        }
        let Ok(canonical) = path.canonicalize() else {
            continue;
        };
        if !seen_canon.insert(canonical.clone()) {
            continue; // already indexed under an earlier (more specific) root
        }
        let module_path = namespace(tag, &rel_module_path(root, &canonical));
        if is_spec {
            spec_files.push((canonical, module_path));
        } else {
            candidates.push((canonical, module_path));
        }
    }
    // WalkDir hands back readdir order, which differs between machines and between
    // runs after a rewrite. File order is edge order, and the store keys edges by
    // insertion index, so this is what makes two indexes of one tree comparable.
    candidates.sort();

    spec_files.sort();
    let mut parsed: Vec<(CachedFile, Change)> = candidates
        .par_iter()
        .map(|(canonical, module_path)| {
            parse_one(registry, queries, cached, canonical, module_path)
        })
        .collect::<Result<Vec<_>>>()?;

    parsed.extend(
        spec_files
            .par_iter()
            .filter_map(|(canonical, module_path)| {
                read_spec(&specs, cached, canonical, module_path)
            })
            .collect::<Vec<_>>(),
    );

    let mut stats = IndexStats::default();
    let mut files = Vec::with_capacity(parsed.len());
    for (file, change) in parsed {
        match change {
            Change::Added => stats.added += 1,
            Change::Changed => stats.changed += 1,
            Change::Unchanged => stats.unchanged += 1,
        }
        files.push(file);
    }
    Ok((files, stats))
}

enum Change {
    Added,
    Changed,
    Unchanged,
}

/// A spec file's facts, cached on content hash exactly as a parsed file's are.
///
/// `None` when the text is not the kind of document its extension allows — a repo
/// holds far more YAML than it holds API descriptions, and the alternative is
/// parsing all of it.
fn read_spec(
    specs: &[Box<dyn lang::spec::SpecDetector>],
    cached: &HashMap<String, CachedFile>,
    canonical: &Path,
    module_path: &str,
) -> Option<(CachedFile, Change)> {
    let detector = lang::spec::detector_for(specs, canonical)?;
    let source = parse::read_source(canonical).ok()?;
    if !detector.looks_like_one(&source) {
        return None;
    }
    let hash = parse::content_hash(&source);
    let (extract, change) = match cached.get(module_path) {
        Some(c) if c.hash == hash => (c.extract.clone(), Change::Unchanged),
        Some(_) => (spec_extract(detector, &source), Change::Changed),
        None => (spec_extract(detector, &source), Change::Added),
    };
    Some((
        CachedFile {
            canonical: canonical.to_owned(),
            module_path: module_path.to_owned(),
            hash,
            extract,
        },
        change,
    ))
}

fn spec_extract(detector: &dyn lang::spec::SpecDetector, source: &str) -> parse::FileExtract {
    parse::FileExtract {
        cross: detector.facts(source),
        ..Default::default()
    }
}

fn parse_one(
    registry: &[Box<dyn LanguageAdapter>],
    queries: &HashMap<&str, Queries>,
    cached: &HashMap<String, CachedFile>,
    canonical: &Path,
    module_path: &str,
) -> Result<(CachedFile, Change)> {
    let adapter = lang::adapter_for(registry, canonical)
        .context("adapter vanished between discovery and parse")?;
    let source = parse::read_source(canonical)
        .with_context(|| format!("cannot read {}", canonical.display()))?;
    let hash = parse::content_hash(&source);

    let parse = || {
        let q = queries
            .get(adapter.id())
            .context("missing compiled queries for adapter")?;
        // a file may embed another language (a `.vue`/`.html` <script>); hand the
        // extractor every adapter + its queries so it can parse those regions too
        let embed = parse::EmbedCtx { registry, queries };
        parse::extract_file(&source, adapter, module_path, q, Some(&embed))
    };
    let (extract, change) = match cached.get(module_path) {
        Some(c) if c.hash == hash => (c.extract.clone(), Change::Unchanged),
        Some(_) => (parse()?, Change::Changed),
        None => (parse()?, Change::Added),
    };
    Ok((
        CachedFile {
            canonical: canonical.to_owned(),
            module_path: module_path.to_owned(),
            hash,
            extract,
        },
        change,
    ))
}

/// Lookup tables built once from all definitions, across every root.
///
/// The split down the middle is the rule that makes a multi-repo index safe:
/// **path-evidenced lookups cross roots, name-guessed ones don't.** An import that
/// resolved to a file landed on *that* file, wherever it lives. A bare identifier
/// matching in another repo is not evidence of anything — and letting it match
/// would change repo A's edges whenever repo B is added to the index, both by
/// diluting 1/N confidences and by pushing candidate sets past
/// `MAX_PATH_CANDIDATES` until an edge disappears.
#[derive(Default)]
struct DefIndex {
    /// (file, exported name) → symbol
    export_table: HashMap<(PathBuf, String), SymbolId>,
    /// file → (name → symbols)
    file_defs: HashMap<PathBuf, HashMap<String, Vec<SymbolId>>>,
    /// file → exported symbols (for the single-default-export heuristic)
    file_exports: HashMap<PathBuf, Vec<SymbolId>>,
    /// file → the definition its adapter marked as the default export
    file_default: HashMap<PathBuf, SymbolId>,
    /// (package directory, exported name) → symbols. A Go package is a directory of
    /// files sharing one namespace, so a `config.Foo()` call resolves against every
    /// file in `internal/config/`, not one. Keyed by the file's parent dir. See #85.
    pkg_exports: HashMap<(PathBuf, String), Vec<SymbolId>>,
    /// (directory, name) → top-level definitions, exported or not, for a language
    /// whose package is its directory ([`lang::LanguageAdapter::bare_calls_see_package`]).
    pkg_defs: HashMap<(PathBuf, String), Vec<SymbolId>>,
    /// (root, class, method) → symbols
    methods_by_class: HashMap<(usize, String, String), Vec<SymbolId>>,
    /// (root, method) → symbols (candidate fallback)
    methods_by_name: HashMap<(usize, String), Vec<SymbolId>>,
    /// (root, owner, name) → symbols, for qualified calls. The owner is whatever the
    /// language puts before the name in a qualified name: `Client` for Rust's
    /// `Client::new`, `A` for TypeScript's `A.foo`.
    by_owner: HashMap<(usize, String, String), Vec<SymbolId>>,
    /// (root, name) → every definition with that name in that root. Only consulted
    /// for a qualified call whose owner didn't match, and only when few enough
    /// candidates remain to mean something.
    by_name: HashMap<(usize, String), Vec<SymbolId>>,
    /// which root each symbol came from, so an edge that leaves one can be priced
    /// for it
    root_of: HashMap<SymbolId, usize>,
    /// (root, name) → definitions a *bare* name can reach from any file in a
    /// language with one flat linkage namespace. Restricted to exported
    /// definitions — internal linkage (`static`) is invisible outside its own
    /// file — and to definitions whose qualified name *is* the bare name, so a
    /// class member (`Foo.bar`) never enters: it lives in its class's namespace,
    /// not the linker's. Only consulted when the calling file's adapter answers
    /// `bare_calls_resolve_globally`. See #116.
    global_linkage: HashMap<(usize, String), Vec<SymbolId>>,
    /// symbols a bare call can never name. A struct field and a getter routinely
    /// share a name (`Config.path` and `fn path(&self)`), so once fields became
    /// symbols every such call split its confidence across both — 26 call edges in
    /// this repo alone dropped from 0.95 to 0.475 against a field that cannot be
    /// invoked. Kept as the exclusion rather than a callable allow-list so a kind
    /// added later is a candidate until someone rules it out, which is the
    /// direction that fails loudly.
    uncallable: HashSet<SymbolId>,
    /// Functions and methods, by kind: the only things a function passed as a
    /// value can name. An identifier argument is far more often a plain variable.
    functions: HashMap<SymbolId, NodeKind>,
    /// [`lang::LanguageAdapter::linkage_family`] of the file each definition is in.
    /// A call resolved by name keeps only candidates from its own family (#134).
    family_of: HashMap<SymbolId, &'static str>,
    /// the file each definition is in, for a search scoped to a package directory
    file_of: HashMap<SymbolId, PathBuf>,
}

/// The trailing identifier of a qualified name or path — `Client` from
/// `crate::store::Client`, `A` from `A.foo`. Both separators appear across the
/// languages ripple indexes, and only the last segment is ever the owner.
fn last_segment(path: &str) -> &str {
    // trailing separators first: an owner is derived by cutting the name off a
    // qualified name, which leaves `Client::` — and splitting that yields nothing
    let path = path.trim().trim_end_matches([':', '.']);
    path.rsplit([':', '.']).next().unwrap_or(path).trim()
}

/// Phase 2: emit def + module nodes and build the lookup tables. `file_root[i]` is
/// which indexed root `files[i]` came from — one entry per file, in the same order.
fn index_defs(
    files: &[CachedFile],
    file_root: &[usize],
    file_family: &[&'static str],
) -> (DefIndex, Vec<Node>) {
    let mut idx = DefIndex::default();
    let mut nodes: Vec<Node> = Vec::new();
    // identity is (path, qualified name), so several definitions of one symbol share
    // an id — clauses, overloads, a reopened class. They used to be pushed as
    // separate nodes and then silently overwrite each other in the store's id-keyed
    // table, losing every definition site but the last. Collapse here instead, and
    // keep the spans.
    let mut at: HashMap<SymbolId, usize> = HashMap::new();
    // a field and a function can collapse onto one id; that id is still callable
    let mut callable: HashSet<SymbolId> = HashSet::new();

    for ((f, &root), &family) in files.iter().zip(file_root).zip(file_family) {
        let by_name = idx.file_defs.entry(f.canonical.clone()).or_default();
        for d in &f.extract.defs {
            idx.family_of.insert(d.id, family);
            idx.file_of.insert(d.id, f.canonical.clone());
            if d.qualified_name == d.name {
                if let Some(dir) = f.canonical.parent() {
                    idx.pkg_defs
                        .entry((dir.to_path_buf(), d.name.clone()))
                        .or_default()
                        .push(d.id);
                }
            }
            by_name.entry(d.name.clone()).or_default().push(d.id);
            if d.is_default_export {
                idx.file_default.insert(f.canonical.clone(), d.id);
            }
            if d.is_exported {
                idx.export_table
                    .insert((f.canonical.clone(), d.name.clone()), d.id);
                idx.file_exports
                    .entry(f.canonical.clone())
                    .or_default()
                    .push(d.id);
                if let Some(dir) = f.canonical.parent() {
                    idx.pkg_exports
                        .entry((dir.to_path_buf(), d.name.clone()))
                        .or_default()
                        .push(d.id);
                }
                if d.qualified_name == d.name {
                    idx.global_linkage
                        .entry((root, d.name.clone()))
                        .or_default()
                        .push(d.id);
                }
            }
            if d.kind == NodeKind::Method {
                if let Some(class) = owner_of(&d.qualified_name, &d.name) {
                    idx.methods_by_class
                        .entry((root, class.to_owned(), d.name.clone()))
                        .or_default()
                        .push(d.id);
                    idx.methods_by_name
                        .entry((root, d.name.clone()))
                        .or_default()
                        .push(d.id);
                }
            }
            idx.by_name
                .entry((root, d.name.clone()))
                .or_default()
                .push(d.id);
            if d.kind == NodeKind::Field {
                idx.uncallable.insert(d.id);
            } else {
                callable.insert(d.id);
            }
            if matches!(d.kind, NodeKind::Function | NodeKind::Method) {
                idx.functions.insert(d.id, d.kind);
            }
            idx.root_of.insert(d.id, root);
            // an owner is anything the qualified name carries in front of the name
            if d.qualified_name.len() > d.name.len() && d.qualified_name.ends_with(&d.name) {
                let owner =
                    last_segment(&d.qualified_name[..d.qualified_name.len() - d.name.len()]);
                if !owner.is_empty() {
                    idx.by_owner
                        .entry((root, owner.to_owned(), d.name.clone()))
                        .or_default()
                        .push(d.id);
                }
            }
            match at.get(&d.id) {
                Some(&i) => {
                    let node: &mut Node = &mut nodes[i];
                    if !node.definition_spans().any(|s| s == d.span) {
                        node.extra_spans.push(d.span);
                    }
                    // `const f = () => …` matches both the variable pattern and the
                    // function one, and which arrives first is a property of the
                    // query engine rather than of the language. The more specific
                    // kind wins, so a bound function is a function (#53).
                    if node.kind == NodeKind::Variable && d.kind == NodeKind::Function {
                        node.kind = NodeKind::Function;
                    }
                }
                None => {
                    at.insert(d.id, nodes.len());
                    nodes.push(d.clone());
                }
            }
        }
        let module = module_node(&f.module_path);
        idx.root_of.insert(module.id, root);
        nodes.push(module);
    }
    idx.uncallable.retain(|id| !callable.contains(id));
    (idx, nodes)
}

/// Phase 3: resolve imports and calls into edges, over every root at once.
///
/// One pass rather than one per root: an import that names a package declared in
/// another indexed repo resolves to a file that only a shared `by_path` knows
/// about. What stays per-root is the *guessing* — see `DefIndex` — and the
/// tsconfig context, which `Workspaces` picks per file.
fn link(
    files: &[CachedFile],
    file_root: &[usize],
    idx: &DefIndex,
    registry: &[Box<dyn LanguageAdapter>],
    ws: &Workspaces,
) -> (Vec<Edge>, Vec<Node>, Vec<Dangling>) {
    let mut sink = LinkSink::default();
    // a barrel file has to be looked up by path when an import lands on it
    let by_path: HashMap<&Path, &CachedFile> =
        files.iter().map(|f| (f.canonical.as_path(), f)).collect();
    for (f, &root) in files.iter().zip(file_root) {
        let module_id = module_symbol(&f.module_path);
        let scope = resolve_imports(f, root, idx, &by_path, registry, ws, &mut sink);
        // the adapter decides, so `resolve` never learns which language this is
        let adapter = lang::adapter_for(registry, &f.canonical);
        let rules = CallRules {
            global_linkage: adapter.is_some_and(|a| a.bare_calls_resolve_globally()),
            self_calls: adapter.is_some_and(|a| a.bare_call_in_method_is_self_call()),
            family: adapter.map_or("", |a| a.linkage_family()),
            member_fallback: adapter.is_none_or(|a| a.member_calls_fall_back_by_name()),
            package: adapter.is_some_and(|a| a.bare_calls_see_package()),
        };
        resolve_calls(f, root, idx, module_id, &scope, rules, &mut sink);
    }
    credit_constructors(files, registry, &mut sink.edges);
    // deterministic node order: edge order already is, and the store keys by id,
    // but a stable node list keeps two indexes of one tree comparable
    let mut external_nodes: Vec<Node> = sink.externals.into_values().collect();
    external_nodes.sort_by_key(|n| n.id.0);
    let mut dangling = sink.dangling;
    dangling.sort_by(|a, b| {
        (&a.module_path, a.site.start_line, a.site.start_col, &a.name).cmp(&(
            &b.module_path,
            b.site.start_line,
            b.site.start_col,
            &b.name,
        ))
    });
    (sink.edges, external_nodes, dangling)
}

/// A call that reaches a class also reaches its constructor (`Cls()` runs
/// `Cls.__init__`, `new Ky()` runs `Ky.constructor`).
///
/// The call is resolved to the class, which is right for "who uses this type",
/// but the constructor itself was left with no callers, so impact on the
/// `__init__` a fix changed reached nothing (#175). The copy keeps the call's
/// confidence and site: it is the same call, seen from the method it runs.
fn credit_constructors(
    files: &[CachedFile],
    registry: &[Box<dyn LanguageAdapter>],
    edges: &mut Vec<Edge>,
) {
    let mut ctors: HashMap<SymbolId, Vec<SymbolId>> = HashMap::new();
    for f in files {
        let Some(adapter) = lang::adapter_for(registry, &f.canonical) else {
            continue;
        };
        let names = adapter.constructor_names();
        if names.is_empty() {
            continue;
        }
        let defs = &f.extract.defs;
        for class in defs.iter().filter(|n| n.kind == NodeKind::Class) {
            let found: Vec<SymbolId> = defs
                .iter()
                .filter(|m| {
                    m.kind == NodeKind::Method
                        && names.iter().any(|ctor| {
                            m.qualified_name.strip_suffix(ctor).is_some_and(|owner| {
                                owner.strip_suffix('.') == Some(class.qualified_name.as_str())
                            })
                        })
                })
                .map(|m| m.id)
                .collect();
            if !found.is_empty() {
                ctors.insert(class.id, found);
            }
        }
    }
    if ctors.is_empty() {
        return;
    }
    let credited: Vec<Edge> = edges
        .iter()
        .filter(|e| e.kind == EdgeKind::Calls)
        .flat_map(|e| {
            ctors.get(&e.dst).into_iter().flatten().map(|&ctor| Edge {
                dst: ctor,
                ..e.clone()
            })
        })
        .collect();
    edges.extend(credited);
}

/// The two accumulators `link` fills as it resolves each file: the edge list and
/// the deduped set of `External` nodes minted by the binding pass. Bundled so
/// `resolve_imports` stays under the argument limit.
#[derive(Default)]
struct LinkSink {
    edges: Vec<Edge>,
    externals: HashMap<SymbolId, Node>,
    dangling: Vec<Dangling>,
}

impl LinkSink {
    /// Mint (or reuse) an external `dep.symbol` node and return its id. Deduped
    /// by id, so every reference to the same external symbol shares one node.
    fn external_symbol(&mut self, dep: &str, symbol: &str) -> SymbolId {
        let sym_id = external_symbol_id(dep, symbol);
        let qn = format!("{dep}.{symbol}");
        self.externals
            .entry(sym_id)
            .or_insert_with(|| external_node(sym_id, symbol, &qn, dep));
        sym_id
    }
}

/// What a file's imports bind, for resolving its call sites. Names bound to a
/// project symbol, to a local module file (namespace import), or to an external
/// dependency key (namespace / plain `import pkg`).
#[derive(Default)]
struct ImportScope {
    /// local name → the single project symbol it imports
    bindings: HashMap<String, SymbolId>,
    /// local name → the local file it names as a whole (`import * as ns`)
    modules: HashMap<String, PathBuf>,
    /// local name → external dep-key, for a namespace/plain import that resolved
    /// outside the roots (`import * as React from "react"`, `import os`). A member
    /// call on such a name binds to `dep.method`.
    ext_modules: HashMap<String, String>,
    /// local names bound to a whole module this graph does not contain and has no
    /// dependency node for (Go's `os`, `url`). A member call on one names that
    /// module's function, so it must not fall back to same-named methods here (#134).
    opaque_modules: HashSet<String>,
    /// local name → the several project symbols an import could mean, when the
    /// imported file does not export it and the adapter allows a package search.
    /// A call through the name splits its confidence across them.
    ambiguous: HashMap<String, Vec<SymbolId>>,
    /// local name → the file whose default export it imports, so `worker.fetch()`
    /// can reach a member of an `export default { fetch() {} }` object (#149)
    default_imports: HashMap<String, PathBuf>,
    /// local name → (module path, confidence) of an in-repo file the import named
    /// and that does not define the name: a call through it is dangling (#195)
    dangling: HashMap<String, (String, f32)>,
    /// local name → (file, module path), for a namespace import of a file whose
    /// exports are all its own (no re-exports), so a member it lacks is missing
    known_modules: HashMap<String, (PathBuf, String)>,
}

/// Id of the external module (dep-key) node. Kept in sync with
/// [`external_module_node`] so `link` and any consumer agree on identity.
fn external_module_id(dep: &str) -> SymbolId {
    SymbolId::of(dep, dep)
}

/// Id of an external `dep.symbol` node.
fn external_symbol_id(dep: &str, symbol: &str) -> SymbolId {
    SymbolId::of(dep, &format!("{dep}.{symbol}"))
}

fn external_node(id: SymbolId, name: &str, qualified_name: &str, dep: &str) -> Node {
    Node {
        id,
        kind: NodeKind::External,
        name: name.to_owned(),
        qualified_name: qualified_name.to_owned(),
        module_path: dep.to_owned(),
        span: Span {
            start_line: 0,
            start_col: 0,
            end_line: 0,
            end_col: 0,
        },
        extra_spans: Vec::new(),
        is_exported: false,
        is_default_export: false,
        is_test: false,
        risk: ir::RiskScores::default(),
        doc: None,
        route_path: None,
    }
}

/// Bind a bare import that resolved outside the indexed roots to `External`
/// nodes, minting the dep's module node and an `Imports` edge to it (the
/// import-level floor) for every kind of import, then:
/// - side-effect (`import "polyfill"`): nothing more — no name is bound;
/// - namespace / plain (`import * as ns`, `import os`): record name → dep-key in
///   `ext_modules`, so a later `ns.f()` / `os.f()` member call binds `dep.f`;
/// - named / default: mint the `dep.symbol` node and bind the local name, so a
///   later call to it becomes a `Calls` edge.
fn bind_external(
    adapter: &dyn LanguageAdapter,
    imp: &parse::ImportRec,
    file_module_id: SymbolId,
    scope: &mut ImportScope,
    sink: &mut LinkSink,
) {
    let Some(dep) = adapter.external_dep_key(&imp.specifier) else {
        return; // relative/unresolvable specifier that is not an external package
    };
    let mod_id = external_module_id(&dep);
    sink.externals
        .entry(mod_id)
        .or_insert_with(|| external_node(mod_id, &dep, &dep, &dep));
    sink.edges.push(Edge {
        src: file_module_id,
        dst: mod_id,
        kind: EdgeKind::Imports,
        confidence: CONF_IMPORT,
        site: imp.site,
        source: EdgeSource::Extracted,
    });
    // a side-effect import (`import "polyfill"`) binds nothing — the module node
    // and its import edge are the whole story.
    if imp.is_side_effect() {
        return;
    }
    // a namespace / plain module import (`import * as React`, `import os`) binds the
    // whole module to one name. Record the name → dep-key so a later `React.f()` /
    // `os.f()` member call binds to the external `dep.f` symbol (see resolve_calls).
    if imp.is_namespace() {
        scope.ext_modules.insert(imp.local_name.clone(), dep);
        return;
    }
    let sym_id = sink.external_symbol(&dep, &imp.imported_name);
    scope.bindings.insert(imp.local_name.clone(), sym_id);
}

/// How much a resolution that leaves its repo is worth. The syntax pins the target
/// exactly as well as it does in-repo; what is weaker is the premise underneath —
/// that these two working trees are one program. A consumer usually resolves a
/// published artifact, so the file on disk is the right symbol at a version nobody
/// checked. Multiplied into the edge's own confidence, so an already-ambiguous
/// 1/N call stays proportionally weak (invariant 5).
const CROSS_ROOT: f32 = 0.85;

/// Price an edge for the boundary it crosses, if it crosses one.
fn cross_root_conf(idx: &DefIndex, from_root: usize, dst: SymbolId, conf: f32) -> f32 {
    match idx.root_of.get(&dst) {
        Some(&r) if r != from_root => conf * CROSS_ROOT,
        _ => conf,
    }
}

/// How many re-export hops to follow. Barrels nest (a package index re-exporting
/// feature indexes), but not deeply, and a cycle must not cost anything.
const MAX_REEXPORT_HOPS: usize = 4;

/// The symbol a file exposes under `name`, following `export … from` chains.
///
/// A barrel defines nothing: `import { getFragmentData } from "@/generated/graphql"`
/// lands on an `index.ts` whose entire content is `export * from "./masking"`. Without
/// following that, the import resolves to nothing and every consumer edge is lost —
/// 693 of them on one real app, all through a single generated barrel (issue #27).
fn resolve_export(
    idx: &DefIndex,
    by_path: &HashMap<&Path, &CachedFile>,
    registry: &[Box<dyn LanguageAdapter>],
    ws: &Workspaces,
    file: &Path,
    name: &str,
    hops: usize,
) -> Option<SymbolId> {
    if let Some(&sym) = idx.export_table.get(&(file.to_path_buf(), name.to_owned())) {
        return Some(sym);
    }
    if hops == 0 {
        return None;
    }
    let barrel = by_path.get(file)?;
    let adapter = lang::adapter_for(registry, file)?;
    for re in &barrel.extract.reexports {
        // `export { a as b } from` exposes `b`; the source file knows it as `a`.
        // `export * from` passes every name through unchanged.
        let source_name = match re.exposed_as.as_str() {
            "*" => name,
            exposed if exposed == name => re.name.as_str(),
            _ => continue,
        };
        // the barrel's own context, not the importer's: a chain can hop into
        // another root, where a different tsconfig applies
        let Some(next) = adapter.resolve_import(&re.specifier, file, ws.for_file(file)) else {
            continue;
        };
        // `next` differs from `file` for any real re-export, so a chain shortens the
        // hop budget and a cycle terminates
        if let Some(sym) = resolve_export(idx, by_path, registry, ws, &next, source_name, hops - 1)
        {
            return Some(sym);
        }
    }
    None
}

/// Resolve a file's imports to symbols, emit Imports edges, and return the
/// import scope (local name → symbol / local module / external dep) used by call
/// resolution.
fn resolve_imports(
    f: &CachedFile,
    root: usize,
    idx: &DefIndex,
    by_path: &HashMap<&Path, &CachedFile>,
    registry: &[Box<dyn LanguageAdapter>],
    ws: &Workspaces,
    sink: &mut LinkSink,
) -> ImportScope {
    let module_id = module_symbol(&f.module_path);
    let adapter = lang::adapter_for(registry, &f.canonical);
    let mut scope = ImportScope::default();

    for imp in &f.extract.imports {
        let Some(adapter) = adapter else { continue };
        let Some(target) =
            adapter.resolve_import(&imp.specifier, &f.canonical, ws.for_file(&f.canonical))
        else {
            // bare/unresolved specifier — bind it as an external package so a
            // call to it has a real target node (external-import binding pass)
            bind_external(adapter, imp, module_id, &mut scope, sink);
            if imp.is_namespace() && !scope.ext_modules.contains_key(&imp.local_name) {
                scope.opaque_modules.insert(imp.local_name.clone());
            }
            continue;
        };
        if imp.is_namespace() {
            // the binding names a module, so there is no single symbol to point at;
            // the file's module node is the honest target
            scope.modules.insert(imp.local_name.clone(), target.clone());
            if let Some(m) = by_path.get(target.as_path()) {
                if m.extract.reexports.is_empty() && m.extract.defs.iter().any(|d| d.is_exported) {
                    scope.known_modules.insert(
                        imp.local_name.clone(),
                        (target.clone(), m.module_path.clone()),
                    );
                }
                let dst = module_symbol(&m.module_path);
                sink.edges.push(Edge {
                    src: module_id,
                    dst,
                    kind: EdgeKind::Imports,
                    confidence: cross_root_conf(idx, root, dst, CONF_IMPORT),
                    site: imp.site,
                    source: EdgeSource::Extracted,
                });
            }
            continue;
        }
        if imp.imported_name == "default" {
            scope
                .default_imports
                .insert(imp.local_name.clone(), target.clone());
        }
        let resolved = if imp.imported_name == "default" {
            default_export(idx, &target)
        } else {
            resolve_export(
                idx,
                by_path,
                registry,
                ws,
                &target,
                &imp.imported_name,
                MAX_REEXPORT_HOPS,
            )
        };
        let candidates = match resolved {
            Some(sym) => vec![sym],
            None if adapter.unexported_import_searches_package() => {
                package_candidates(idx, root, &target, &imp.imported_name, adapter)
            }
            None => Vec::new(),
        };
        match candidates.as_slice() {
            [] => {
                // a default import of a file with no marked default may be
                // CommonJS or `export =`, which nothing here models
                let named = !imp.imported_name.is_empty() && imp.imported_name != "default";
                let landed = by_path.get(target.as_path()).filter(|_| named);
                let searches = adapter.unexported_import_searches_package();
                if let Some(t) = landed {
                    if let Some(confidence) =
                        dangling_confidence(f, t, &imp.imported_name, by_path, searches)
                    {
                        scope
                            .dangling
                            .insert(imp.local_name.clone(), (t.module_path.clone(), confidence));
                        sink.dangling.push(Dangling {
                            src: module_id,
                            module_path: f.module_path.clone(),
                            name: imp.imported_name.clone(),
                            target_module: t.module_path.clone(),
                            kind: DanglingKind::Import,
                            site: imp.site,
                            confidence,
                        });
                    }
                }
                continue;
            }
            [sym] => {
                scope.bindings.insert(imp.local_name.clone(), *sym);
            }
            many => {
                scope
                    .ambiguous
                    .insert(imp.local_name.clone(), many.to_vec());
            }
        }
        let n = candidates.len() as f32;
        for sym in candidates {
            sink.edges.push(Edge {
                src: module_id,
                dst: sym,
                kind: EdgeKind::Imports,
                confidence: cross_root_conf(idx, root, sym, CONF_IMPORT / n),
                site: imp.site,
                source: EdgeSource::Extracted,
            });
        }
    }
    scope
}

/// How sure resolution is that `name` really is missing from `target`, or `None`
/// when it cannot tell.
///
/// Only a claim worth making is made. A file that exports nothing is one whose
/// exports this adapter does not see. `from pkg import sub` and Rust's
/// `use crate::store` name a module beside the target, not a symbol in it. A
/// target that re-exports may pass the name through a chain resolution did not
/// follow, and an adapter that searches packages does so because `pub use` is not
/// modelled; both lower the confidence rather than drop the record.
///
/// A name the importing file defines itself is no claim either: the path may name
/// that very file in a way the adapter does not model, as Rust's `use super::x`
/// does from an inline `mod tests`.
fn dangling_confidence(
    importer: &CachedFile,
    target: &CachedFile,
    name: &str,
    by_path: &HashMap<&Path, &CachedFile>,
    searches_package: bool,
) -> Option<f32> {
    if importer.extract.defs.iter().any(|d| d.name == name) {
        return None;
    }
    // defined but not exported is a visibility rule the adapter may not model
    // (Python imports `_private` names fine), not a missing name
    let defs = &target.extract.defs;
    if !defs.iter().any(|d| d.is_exported) || defs.iter().any(|d| d.name == name) {
        return None;
    }
    let dir = target.canonical.parent()?;
    let names_a_module = by_path.keys().any(|p| {
        let file_is =
            p.file_stem().and_then(|s| s.to_str()) == Some(name) && p.parent() == Some(dir);
        let dir_is = p
            .parent()
            .and_then(Path::file_name)
            .and_then(|s| s.to_str())
            == Some(name)
            && p.parent().and_then(Path::parent) == Some(dir);
        file_is || dir_is
    });
    if names_a_module {
        return None;
    }
    Some(if searches_package {
        DANGLING_PACKAGE
    } else if target.extract.reexports.is_empty() {
        DANGLING_PLAIN
    } else {
        DANGLING_BARREL
    })
}

/// The in-repo module a reference that resolved to nothing should have found
/// its name in, when an import pins one: a bare call through a dangling import,
/// or a member call on a namespace import whose file has no such export.
fn dangling_target(r: &RefRec, scope: &ImportScope, idx: &DefIndex) -> Option<(String, f32)> {
    match (r.kind, r.receiver.as_ref()) {
        (RefKind::Call, _) if r.qualifier.is_none() => scope.dangling.get(&r.name).cloned(),
        (RefKind::Member, Some(Receiver::Ident(v))) => {
            let (file, module) = scope.known_modules.get(v)?;
            let defined = idx
                .file_defs
                .get(file)
                .is_some_and(|names| names.contains_key(&r.name));
            (!defined).then(|| (module.clone(), DANGLING_MEMBER))
        }
        _ => None,
    }
}

/// Exported definitions named `name` anywhere under `target`'s directory, in the
/// importing file's language family. For an import that reached a package root
/// whose export table does not list the name: Rust re-exports a submodule's item
/// with `pub use`, which is not modelled, so the item's own file is found by name.
/// Too many candidates is no answer at all.
fn package_candidates(
    idx: &DefIndex,
    root: usize,
    target: &Path,
    name: &str,
    adapter: &dyn LanguageAdapter,
) -> Vec<SymbolId> {
    let Some(dir) = target.parent() else {
        return Vec::new();
    };
    let family = adapter.linkage_family();
    let mut found: Vec<SymbolId> = idx
        .by_name
        .get(&(root, name.to_owned()))
        .into_iter()
        .flatten()
        .copied()
        .filter(|id| idx.family_of.get(id) == Some(&family))
        .filter(|id| {
            idx.file_of.get(id).is_some_and(|file| {
                file.starts_with(dir)
                    && idx.export_table.get(&(file.clone(), name.to_owned())) == Some(id)
            })
        })
        .collect();
    found.sort_unstable();
    found.dedup();
    if found.len() > MAX_PATH_CANDIDATES {
        return Vec::new();
    }
    found
}

/// What the calling file's language says about unqualified calls — the two
/// adapter answers `resolve_calls` needs, bundled so the resolver still never
/// learns which language it is looking at.
#[derive(Clone, Copy)]
struct CallRules {
    /// [`lang::LanguageAdapter::bare_calls_resolve_globally`]: an unqualified call
    /// that binds to nothing in scope falls back to the project's file-scope names
    /// instead of dropping.
    global_linkage: bool,
    /// [`lang::LanguageAdapter::bare_call_in_method_is_self_call`]: an unqualified
    /// call inside a member function means `this.m()`.
    self_calls: bool,
    /// [`lang::LanguageAdapter::linkage_family`]: which definitions a call in this
    /// file can name at all.
    family: &'static str,
    /// [`lang::LanguageAdapter::member_calls_fall_back_by_name`]
    member_fallback: bool,
    /// [`lang::LanguageAdapter::bare_calls_see_package`]
    package: bool,
}

/// Resolve a file's call sites (bare + member) into Calls edges.
fn resolve_calls(
    f: &CachedFile,
    root: usize,
    idx: &DefIndex,
    module_id: SymbolId,
    scope: &ImportScope,
    rules: CallRules,
    sink: &mut LinkSink,
) {
    let empty = HashMap::new();
    let local = idx.file_defs.get(&f.canonical).unwrap_or(&empty);

    // defs sorted by start position → O(log n + siblings) enclosing lookup per ref
    let mut defs_by_start: Vec<&Node> = f.extract.defs.iter().collect();
    defs_by_start.sort_by_key(|d| (d.span.start_line, d.span.start_col));

    let types = Bindings::new(&f.extract.bindings, &defs_by_start);

    for r in &f.extract.refs {
        let enclosing = enclosing_def(&defs_by_start, r.site);
        let src_id = enclosing.map_or(module_id, |n| n.id);

        // In languages where a definition is itself a call (Elixir's `def f(x)`),
        // the definition's own name parses as a call in its header. Such a ref
        // names the definition, so drop it — otherwise every function gains a
        // self-edge, and every multi-clause function links its clauses together.
        //
        // Unqualified calls only: a member call is never a definition header, and
        // treating it as one silently dropped `class A { foo() { b.foo(); } }`,
        // where the real call to `B.foo` shares a line with `A.foo`'s definition.
        let is_def_header = r.kind == RefKind::Call
            && enclosing
                .is_some_and(|d| d.name == r.name && r.site.start_line == d.span.start_line);
        if is_def_header {
            continue;
        }

        let (mut targets, base_conf) = match r.kind {
            RefKind::Call => {
                match resolve_qualified(&r.name, r.qualifier.as_deref(), local, idx, root) {
                    // an explicit qualifier names its target, so it decides — including
                    // deciding that nothing here matches. Consulting same-file names
                    // first made `Client::new()` resolve to whatever local `new` existed.
                    Some(resolved) => resolved,
                    // an implicit `this.m()` outranks the bare-name ladder: the
                    // enclosing class is the receiver the language wrote down (#120)
                    None => {
                        resolve_self_call(&r.name, enclosing, local, idx, root, rules.self_calls)
                            .unwrap_or_else(|| {
                                resolve_bare(&r.name, &f.canonical, local, scope, idx, root, rules)
                            })
                    }
                }
            }
            RefKind::Member => {
                // only the receiver's own type is ever consulted, so ask for that
                // one name rather than building the file's whole map per reference
                let recv_type = match r.receiver.as_ref() {
                    Some(Receiver::Ident(v)) => types.type_of(v, r.site, enclosing),
                    _ => None,
                };
                // a local declaration of the receiver name shadows any import of the
                // same name: `const React = makeFake(); React.foo()` is not the
                // imported `React`, so it must not bind to an external/module symbol.
                let shadowed = recv_type.is_some();
                let ext_dep = if shadowed {
                    None
                } else {
                    external_module_receiver(r.receiver.as_ref(), &scope.ext_modules)
                };
                // a receiver bound to a whole local module is pinned by the import,
                // so the method is whatever that module exports under this name. The
                // target is a single file (a TS `import * as ns`) or a package
                // directory (a Go import); try the file export table, then the
                // directory-keyed package exports (#85).
                let default_member = match r.receiver.as_ref() {
                    Some(Receiver::Ident(v)) if !shadowed => scope
                        .default_imports
                        .get(v)
                        .map(|file| default_members(idx, root, file, &r.name)),
                    _ => None,
                };
                if let Some(found) = default_member.filter(|f| !f.is_empty()) {
                    (found, CONF_KNOWN_RECEIVER)
                } else if let Some(target) = module_receiver(r.receiver.as_ref(), &scope.modules) {
                    if let Some(sym) = idx.export_table.get(&(target.clone(), r.name.clone())) {
                        (vec![*sym], CONF_KNOWN_RECEIVER)
                    } else if let Some(syms) = idx.pkg_exports.get(&(target, r.name.clone())) {
                        (syms.clone(), CONF_KNOWN_RECEIVER)
                    } else {
                        (Vec::new(), CONF_KNOWN_RECEIVER)
                    }
                } else if matches!(r.receiver.as_ref(), Some(Receiver::Ident(v))
                    if !shadowed && scope.opaque_modules.contains(v))
                {
                    (Vec::new(), CONF_KNOWN_RECEIVER)
                } else if let Some(dep) = ext_dep {
                    // `React.useState()` / `os.system()` — the receiver names an
                    // external module, so the method is that dep's `dep.method` symbol
                    let sym = sink.external_symbol(&dep, &r.name);
                    (vec![sym], CONF_KNOWN_RECEIVER)
                } else {
                    resolve_member(
                        &r.name,
                        r.receiver.as_ref(),
                        enclosing,
                        recv_type,
                        idx,
                        root,
                        // `f(obj.data)` names whatever field `obj` has: guessing by
                        // name would link every same-named method in the repo
                        rules.member_fallback && !r.value,
                    )
                }
            }
        };

        // `plan(…)` names the function `plan`, never the struct field beside it.
        // Dropping these before the count matters as much as the edge itself: a
        // candidate that cannot be called still divides the 1/N confidence.
        if r.kind == RefKind::Call {
            targets.retain(|id| !idx.uncallable.contains(id));
        }
        if r.value {
            // a bare name can only be a free function: a method needs its receiver,
            // and matching one by name turned the loop variable in
            // `for (const [key, value] of body)` into a reference to a `value()` method
            let bare = r.kind == RefKind::Call;
            targets.retain(|id| match idx.functions.get(id) {
                Some(NodeKind::Method) => !bare,
                Some(_) => true,
                None => false,
            });
        }
        // a name shared across languages is a coincidence, not a call: the Rust
        // tests calling `client.lookup()` linked to a Java fixture's `lookup` (#134).
        // External symbols carry no family and are kept.
        targets.retain(|id| idx.family_of.get(id).is_none_or(|f| *f == rules.family));

        // several definitions can share one id — Elixir's multi-clause functions
        // and default args all key to (module, name). They are one target, so
        // dedup before counting or the confidence is diluted by a phantom
        // ambiguity and the same edge is emitted once per clause.
        targets.sort_unstable();
        targets.dedup();

        if targets.is_empty() {
            if let Some((target_module, confidence)) = dangling_target(r, scope, idx) {
                sink.dangling.push(Dangling {
                    src: src_id,
                    module_path: f.module_path.clone(),
                    name: r.name.clone(),
                    target_module,
                    kind: DanglingKind::Call,
                    site: r.site,
                    confidence,
                });
            }
        }

        let n = targets.len() as f32;
        for t in targets.into_iter().filter(|&t| t != src_id) {
            let conf = if n <= 1.0 { base_conf } else { base_conf / n };
            sink.edges.push(Edge {
                src: src_id,
                dst: t,
                kind: if r.value {
                    EdgeKind::References
                } else {
                    EdgeKind::Calls
                },
                confidence: cross_root_conf(idx, root, t, conf),
                site: r.site,
                source: EdgeSource::Extracted,
            });
        }
    }
}

/// Unqualified-call resolution ladder. Returns (targets, base confidence).
///
/// Same-file definitions first, then what the file's imports bound by name. Both
/// are path- or syntax-evidenced, so they are the whole ladder for every language
/// whose names live in modules.
///
/// `global_linkage` adds a third rung for C and C++, where a bare call really does
/// resolve against the whole program (see
/// [`lang::LanguageAdapter::bare_calls_resolve_globally`]) — an `#include` binds a
/// file, not the names in it, so without this rung a `.h`/`.c` split project has no
/// cross-file call graph at all (#116). Guarded three ways so it finds edges rather
/// than inventing them: only *exported* file-scope definitions are candidates (a
/// `static` function has internal linkage and is unreachable from another file), a
/// name matching more candidates than `MAX_PATH_CANDIDATES` drops instead of
/// spraying, and the caller divides confidence by the number that survive.
fn resolve_bare(
    name: &str,
    file: &Path,
    local: &HashMap<String, Vec<SymbolId>>,
    scope: &ImportScope,
    idx: &DefIndex,
    root: usize,
    rules: CallRules,
) -> (Vec<SymbolId>, f32) {
    if let Some(ids) = local.get(name) {
        if !ids.is_empty() {
            return (ids.clone(), CONF_LOCAL_CALL);
        }
    }
    if let Some(&sym) = scope.bindings.get(name) {
        return (vec![sym], CONF_LOCAL_CALL);
    }
    if let Some(ids) = scope.ambiguous.get(name) {
        return (ids.clone(), CONF_LOCAL_CALL);
    }
    // a Go package is its directory: another file's top-level name is in scope
    // with no import (#136)
    if rules.package {
        let in_package = file
            .parent()
            .and_then(|dir| idx.pkg_defs.get(&(dir.to_path_buf(), name.to_owned())));
        if let Some(ids) = in_package.filter(|ids| !ids.is_empty()) {
            return (ids.clone(), CONF_LOCAL_CALL);
        }
    }
    if !rules.global_linkage {
        return (Vec::new(), CONF_LOCAL_CALL);
    }
    let mut candidates: Vec<SymbolId> = idx
        .global_linkage
        .get(&(root, name.to_owned()))
        .cloned()
        .unwrap_or_default();
    // one id can be pushed per definition site (a repeated declaration, an
    // overload); collapse before counting or `MAX_PATH_CANDIDATES` rejects a name
    // that has exactly one target
    candidates.sort_unstable();
    candidates.dedup();
    if candidates.len() > MAX_PATH_CANDIDATES {
        return (Vec::new(), CONF_GLOBAL_LINKAGE);
    }
    (prefer_local(&candidates, name, local), CONF_GLOBAL_LINKAGE)
}

/// Qualified-call resolution ladder. Returns (targets, base confidence).
///
/// A path call is the normal way one Rust module calls another, so resolving only
/// same-file names left `impact` blind on any Rust project — it reported zero
/// dependents for functions used across crates.
///
/// The qualifier is what makes this safe: `Client::new` prefers a `new` defined on
/// `Client`, so it can't drag in every other `new`. Only when no owner matches does
/// it fall back to the name alone, and then only if the candidates are few enough to
/// be worth showing.
/// `None` means "no qualifier, no opinion" — fall back to scope. `Some(empty)` is a
/// verdict: the qualifier named something this graph doesn't contain.
fn resolve_qualified(
    name: &str,
    qualifier: Option<&str>,
    local: &HashMap<String, Vec<SymbolId>>,
    idx: &DefIndex,
    root: usize,
) -> Option<(Vec<SymbolId>, f32)> {
    let qualifier = qualifier?;
    let owner = last_segment(qualifier);
    if let Some(ids) = idx.by_owner.get(&(root, owner.to_owned(), name.to_owned())) {
        return Some((prefer_local(ids, name, local), CONF_QUALIFIED_OWNER));
    }
    // A capitalized qualifier names a *type*, and the type is either ours or it
    // isn't: `Vec::new()` and `HashMap::new()` must resolve to nothing rather than
    // to whatever `new` happens to exist. Falling back on the bare name linked
    // every collection constructor in the repo to an unrelated `Adapter::new`.
    if owner.starts_with(char::is_uppercase) {
        return Some((Vec::new(), CONF_QUALIFIED_OWNER));
    }
    // A lowercase qualifier is a module or crate path (`resolve::link_cross_service`),
    // where the name alone is the only handle we have.
    Some(match idx.by_name.get(&(root, name.to_owned())) {
        Some(ids) if ids.len() <= MAX_PATH_CANDIDATES => {
            (prefer_local(ids, name, local), CONF_QUALIFIED_NAME)
        }
        _ => (Vec::new(), CONF_QUALIFIED_NAME),
    })
}

/// Candidates defined in the calling file, if any. Several files can define the
/// same qualified name — ripple itself has four `Adapter::new` — and inside one of
/// them the call plainly means its own.
fn prefer_local(
    candidates: &[SymbolId],
    name: &str,
    local: &HashMap<String, Vec<SymbolId>>,
) -> Vec<SymbolId> {
    let here: Vec<SymbolId> = local
        .get(name)
        .map(|ids| {
            ids.iter()
                .filter(|id| candidates.contains(id))
                .copied()
                .collect()
        })
        .unwrap_or_default();
    if here.is_empty() {
        candidates.to_vec()
    } else {
        here
    }
}

/// An unqualified call inside a member function, in a language whose adapter says
/// that means `this.m()` ([`lang::LanguageAdapter::bare_call_in_method_is_self_call`]).
///
/// `None` — fall through to the ordinary bare ladder — unless all three hold: the
/// language works that way, the call sits inside a class, and that class really
/// defines a method of this name. So this can only ever make a call *more*
/// specific: it never widens a candidate set, and a bare call to a free function
/// is untouched.
///
/// Without it, `~buffered_file() { close(); }` in fmt bound `ostream::close` — a
/// different class's method — at 0.95, which is exactly the confident wrong edge
/// invariant 5 exists to prevent (#120).
fn resolve_self_call(
    method: &str,
    enclosing: Option<&Node>,
    local: &HashMap<String, Vec<SymbolId>>,
    idx: &DefIndex,
    root: usize,
    enabled: bool,
) -> Option<(Vec<SymbolId>, f32)> {
    if !enabled {
        return None;
    }
    let class = enclosing_class(enclosing?)?;
    let ids = idx
        .methods_by_class
        .get(&(root, class.to_owned(), method.to_owned()))?;
    if ids.is_empty() {
        return None;
    }
    // `methods_by_class` is keyed by the class's *simple* name, and a project can
    // hold several classes called `Adapter` or `Factory`. Inside one of them the
    // call plainly means its own, so the calling file decides — same rule the bare
    // ladder already applies (`prefer_local`).
    Some((prefer_local(ids, method, local), CONF_KNOWN_RECEIVER))
}

/// The class a reference sits in, given its innermost enclosing definition: the
/// owner of a member (`buffered_file.close` → `buffered_file`), or the class
/// itself when the reference is in the class body rather than in a captured
/// member — a C++ destructor has no `tags.scm` capture, so `close()` inside
/// `~buffered_file()` reports the class as its enclosing definition.
fn enclosing_class(node: &Node) -> Option<&str> {
    match node.kind {
        NodeKind::Class => Some(node.name.as_str()),
        _ => class_of(node),
    }
}

/// Member-call resolution ladder. Returns (targets, base confidence).
fn resolve_member(
    method: &str,
    receiver: Option<&Receiver>,
    enclosing: Option<&Node>,
    recv_type: Option<&str>,
    idx: &DefIndex,
    root: usize,
    fallback: bool,
) -> (Vec<SymbolId>, f32) {
    let candidates = || {
        if !fallback {
            return Vec::new();
        }
        idx.methods_by_name
            .get(&(root, method.to_owned()))
            .cloned()
            .unwrap_or_default()
    };
    let in_class = |class: &str| {
        idx.methods_by_class
            .get(&(root, class.to_owned(), method.to_owned()))
            .cloned()
            .unwrap_or_default()
    };
    // resolve to a class, else fall back to candidate methods by name
    let by_class = |class: &str, conf: f32| {
        let t = in_class(class);
        if t.is_empty() {
            (candidates(), CONF_CANDIDATE)
        } else {
            (t, conf)
        }
    };

    match receiver {
        Some(Receiver::This) => match enclosing.and_then(class_of) {
            Some(class) => by_class(class, CONF_KNOWN_RECEIVER),
            None => (candidates(), CONF_CANDIDATE),
        },
        Some(Receiver::New(ctor)) => by_class(ctor, CONF_KNOWN_RECEIVER),
        Some(Receiver::Ident(v)) => match recv_type {
            Some(class) => by_class(class, CONF_TYPED_RECEIVER),
            // `Inventory.add()`: a capitalized receiver with no binding is the class
            // itself (a static call, a GDScript `class_name`). Only when that class
            // really has the method; otherwise it is some other value.
            None if v.starts_with(char::is_uppercase) && !in_class(v).is_empty() => {
                (in_class(v), CONF_KNOWN_RECEIVER)
            }
            None => (candidates(), CONF_CANDIDATE),
        },
        _ => (candidates(), CONF_CANDIDATE),
    }
}

/// A file's identifier → type bindings, answered by position rather than file-wide.
///
/// `type_map` used to be one flat map per file, last declaration wins. Two functions
/// binding the same name to different types is ordinary code (`const client = new
/// AdminClient()` in one, `new UserClient()` in the next), and the flat map sent every
/// `client.foo()` in the file to whichever came last.
///
/// Keyed by name because that is how it is asked: a member call consults the type of
/// its receiver and of nothing else. Building the file's whole map per reference —
/// and rescanning every definition inside it to place each binding — made `link`
/// cubic in a file's size, which is what stalled indexing a repo holding a 187k-line
/// generated bundle (#127).
struct Bindings<'a> {
    /// name → its bindings in declaration order, each carrying the containment
    /// facts a lookup needs
    by_name: HashMap<&'a str, Vec<Scoped<'a>>>,
}

/// One binding together with the definitions holding its declaration.
///
/// These are the parts of scope that depend on the *declaration* and not on the
/// reference asking about it, so they are computed once per binding instead of once
/// per (binding, reference) pair.
struct Scoped<'a> {
    rec: &'a parse::BindRec,
    /// class definitions whose span holds the declaration
    classes: Vec<&'a Node>,
    /// container definitions whose span holds the declaration
    containers: Vec<&'a Node>,
    /// whether *any* definition holds it — a binding inside one is not file-level
    held: bool,
}

impl<'a> Scoped<'a> {
    /// Is this binding a member of a class that holds `site` — a field whose type
    /// says what `x.m()` means anywhere in that class?
    ///
    /// The second half is what keeps it from being a class-wide free-for-all: no
    /// definition may hold the binding while leaving the reference out, so a sibling
    /// method's local stays that method's business.
    fn member_in_scope(&self, site_line: u32) -> bool {
        self.classes.iter().any(|d| d.contains_line(site_line))
            && !self.containers.iter().any(|d| !d.contains_line(site_line))
    }
}

impl<'a> Bindings<'a> {
    /// `defs` is the file's definitions: a binding inside one is not in scope for a
    /// reference outside it. Placed by a sweep over their spans in line order, so
    /// the cost is the nesting depth per binding rather than the definition count.
    fn new(records: &'a [parse::BindRec], defs: &[&'a Node]) -> Bindings<'a> {
        let mut spans: Vec<(u32, u32, &'a Node)> = defs
            .iter()
            .flat_map(|d| {
                d.definition_spans()
                    .map(move |s| (s.start_line, s.end_line, *d))
            })
            .collect();
        spans.sort_unstable_by_key(|&(start, end, _)| (start, end));

        let mut order: Vec<&'a parse::BindRec> = records.iter().collect();
        order.sort_by_key(|b| (b.site.start_line, b.site.start_col));

        let mut by_name: HashMap<&'a str, Vec<Scoped<'a>>> = HashMap::new();
        // sweep: `open` holds the spans that started at or before the current line
        // and have not ended, which is exactly the set containing it
        let mut open: Vec<(u32, &'a Node)> = Vec::new();
        let mut next = 0;
        for rec in order {
            let line = rec.site.start_line;
            while next < spans.len() && spans[next].0 <= line {
                let (_, end, node) = spans[next];
                open.push((end, node));
                next += 1;
            }
            open.retain(|&(end, _)| end >= line);
            by_name.entry(rec.name.as_str()).or_default().push(Scoped {
                rec,
                classes: open
                    .iter()
                    .filter(|(_, d)| d.kind == NodeKind::Class)
                    .map(|&(_, d)| d)
                    .collect(),
                containers: open
                    .iter()
                    .filter(|(_, d)| is_container(d.kind))
                    .map(|&(_, d)| d)
                    .collect(),
                held: !open.is_empty(),
            });
        }
        Bindings { by_name }
    }

    /// The type bound to `name` at `site`: one declared inside the enclosing
    /// definition before it, a file-level one before it, or a member of a class that
    /// holds the reference. `Some("")` is a binding whose type the capture did not
    /// pin — the name is taken, which is enough to shadow an import.
    ///
    /// Nearest-preceding wins, which is the closest thing to scope that spans alone can
    /// express — no language knowledge, and shadowing inside a block resolves the same
    /// way a reader would resolve it. A class member is the one exception to
    /// "preceding": a field is in scope throughout the class whether it is written
    /// above the method that uses it or below, so `private Foo x;` at the bottom of a
    /// Java class still types `x.m()` at the top. A local of the same name always wins.
    fn type_of(&self, name: &str, site: Span, enclosing: Option<&Node>) -> Option<&'a str> {
        // (from a local, declaration site, type). One declarator is captured twice —
        // once typed (`const b: Bar`/`new Bar()`), once bare — at the same site; the
        // bare capture carries an empty type. Prefer the non-empty one at a given
        // site so an untyped record never downgrades a known type, while a genuinely
        // later (nearest-preceding) redeclaration still shadows an earlier one.
        let mut best: Option<(bool, Span, &'a str)> = None;
        for b in self.by_name.get(name)? {
            let line = b.rec.site.start_line;
            let local = enclosing.is_some_and(|d| d.contains_line(line));
            let member = !local && b.member_in_scope(site.start_line);
            if !member {
                if (line, b.rec.site.start_col) > (site.start_line, site.start_col) {
                    continue; // declared after the reference
                }
                if !local && b.held {
                    continue; // held by some other definition — not in scope here
                }
            }
            match best {
                // an enclosing binding never displaces a local one
                Some((true, ..)) if !local => {}
                // same declarator seen twice: keep whichever pins a type
                Some((_, esite, etype)) if esite == b.rec.site && !etype.is_empty() => {}
                _ => best = Some((local, b.rec.site, b.rec.type_name.as_str())),
            }
        }
        best.map(|(.., ty)| ty)
    }
}

/// The file a member call's receiver names, when the receiver is a namespace import.
fn module_receiver(
    receiver: Option<&Receiver>,
    modules: &HashMap<String, PathBuf>,
) -> Option<PathBuf> {
    match receiver {
        Some(Receiver::Ident(name)) => modules.get(name.as_str()).cloned(),
        _ => None,
    }
}

/// The external dep-key a member call's receiver names, when the receiver is an
/// external namespace/plain module import (`React.f()` → `react`, `os.f()` → `os`).
fn external_module_receiver(
    receiver: Option<&Receiver>,
    ext_modules: &HashMap<String, String>,
) -> Option<String> {
    match receiver {
        Some(Receiver::Ident(name)) => ext_modules.get(name.as_str()).cloned(),
        _ => None,
    }
}

/// Owner (class/type) of a member node: `Client.get` → `Client`.
///
/// Derived from the qualified name, not the `NodeKind`. A Python method matches both
/// the method and the general-function `tags.scm` pattern; the two captures collapse
/// to one node whose kind is whichever the query engine emitted first, so a method
/// can end up `Function`-kinded — but its qualified name is stably `Class.method`.
/// Keying on kind meant `self.request()` inside such a method lost its class scope
/// and sprayed across every same-named method in sibling classes (found dogfooding a
/// Python OOP codebase). Splitting on the first `.` matches how `methods_by_class` is
/// keyed in `index_defs`.
fn class_of(node: &Node) -> Option<&str> {
    owner_of(&node.qualified_name, &node.name)
}

/// The type a member belongs to, read off its qualified name: `Client` from
/// `Client.send`, `pkg.Client.send` or `Client::send`. `None` unless the qualified
/// name really is `<owner><separator><name>`, so a plain function is never mistaken
/// for a member. Both separators are accepted because that is all the IR says: each
/// adapter writes member paths the way its language does.
fn owner_of<'a>(qualified: &'a str, name: &str) -> Option<&'a str> {
    let prefix = qualified.strip_suffix(name)?;
    if !(prefix.ends_with('.') || prefix.ends_with("::")) {
        return None;
    }
    let owner = last_segment(prefix);
    (!owner.is_empty()).then_some(owner)
}

fn module_symbol(module_path: &str) -> SymbolId {
    SymbolId::module(module_path)
}

fn module_node(module_path: &str) -> Node {
    Node {
        id: module_symbol(module_path),
        kind: NodeKind::Module,
        name: module_path.to_owned(),
        qualified_name: module_path.to_owned(),
        module_path: module_path.to_owned(),
        span: Span {
            start_line: 1,
            start_col: 1,
            end_line: 1,
            end_col: 1,
        },
        extra_spans: Vec::new(),
        is_exported: false,
        is_default_export: false,
        is_test: false,
        risk: ir::RiskScores::default(),
        doc: None,
        route_path: None,
    }
}

/// Innermost def whose span contains `site`, over defs pre-sorted by start.
/// Binary-searches to the last def starting at/before the site, then walks back
/// to the first container — O(log n + siblings) instead of O(defs) per ref.
fn enclosing_def<'a>(defs_by_start: &[&'a Node], site: Span) -> Option<&'a Node> {
    let key = (site.start_line, site.start_col);
    let upper = defs_by_start.partition_point(|d| (d.span.start_line, d.span.start_col) <= key);
    defs_by_start[..upper]
        .iter()
        .rev()
        .find(|d| is_container(d.kind) && contains(d.span, site))
        .copied()
}

/// Can a call be *made by* this kind of definition?
///
/// A `const x = f()` captures `x` as a variable whose span contains the call, and it
/// was the innermost definition, so the edge said `x` called `f` — in const-heavy
/// TypeScript that meant a reviewer read a variable name where the calling function
/// belonged (`flattenKeys ← localeKeys`, where the caller is `checkTranslations`).
/// A callable declared as a const is captured as a function, not a variable, so
/// nothing is lost by excluding value bindings.
fn is_container(kind: NodeKind) -> bool {
    matches!(
        kind,
        NodeKind::Function
            | NodeKind::Method
            | NodeKind::Class
            | NodeKind::Module
            // a single-file component owns the render calls in its template — a ref
            // that falls outside every script function belongs to the component
            | NodeKind::Component
    )
}

fn contains(outer: Span, inner: Span) -> bool {
    (outer.start_line, outer.start_col) <= (inner.start_line, inner.start_col)
        && (outer.end_line, outer.end_col) >= (inner.end_line, inner.end_col)
}

/// Members named `name` of the default-exported object in `file`: definitions owned
/// by `default` that live in that file.
fn default_members(idx: &DefIndex, root: usize, file: &Path, name: &str) -> Vec<SymbolId> {
    idx.by_owner
        .get(&(root, "default".to_owned(), name.to_owned()))
        .into_iter()
        .flatten()
        .copied()
        .filter(|id| idx.file_of.get(id).is_some_and(|f| f == file))
        .collect()
}

fn default_export(idx: &DefIndex, target: &Path) -> Option<SymbolId> {
    if let Some(id) = idx.file_default.get(target) {
        return Some(*id);
    }
    // an adapter that marks nothing: a file exporting one name can only mean that one
    match idx.file_exports.get(target) {
        Some(v) if v.len() == 1 => Some(v[0]),
        _ => None,
    }
}

/// A walk of `root` that skips what the repo itself declares uninteresting.
///
/// Honouring `.gitignore` is not a nicety. A working tree holds build output whose
/// bundles dwarf its source — 656 files under `.output/` and 156 under
/// `storybook-static/` against 323 hand-written ones in the repo that produced #127
/// — and indexing them buries every ranking under definitions nobody wrote.
///
/// Hidden entries stay in: a dotfile is often source, and `.gitignore` already has an
/// opinion about the ones that are not. [`IGNORED_DIRS`] stays as the backstop for a
/// tree that is not a git repo (where `ignore` applies no gitignore rules at all) and
/// for one that never bothered to ignore its own `node_modules`.
pub(crate) fn walk(root: &Path) -> ignore::Walk {
    ignore::WalkBuilder::new(root)
        .hidden(false)
        .filter_entry(|e| !is_ignored_dir(e))
        .build()
}

pub(crate) fn is_ignored_dir(e: &ignore::DirEntry) -> bool {
    e.file_type().is_some_and(|t| t.is_dir())
        && e.file_name()
            .to_str()
            .is_some_and(|n| IGNORED_DIRS.contains(&n))
}

pub(crate) fn rel_module_path(root: &Path, file: &Path) -> String {
    file.strip_prefix(root)
        .unwrap_or(file)
        .to_string_lossy()
        .replace('\\', "/")
}
