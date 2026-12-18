use ir::{EdgeKind, NodeKind, SymbolId};
use std::path::Path;

fn fixture() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/proj")
}

#[test]
fn resolves_cross_file_call_and_import() {
    let r = resolve::build(&fixture()).unwrap();

    let helper = SymbolId::of("a.ts", "helper");
    let run = SymbolId::of("b.ts", "run");
    let boot = SymbolId::of("b.ts", "boot");

    assert!(r.nodes.iter().any(|n| n.id == helper && n.name == "helper"));
    assert!(r.nodes.iter().any(|n| n.id == run && n.name == "run"));

    // run() calls helper() — resolved across files via the import
    assert!(
        r.edges
            .iter()
            .any(|e| e.src == run && e.dst == helper && e.kind == EdgeKind::Calls),
        "run should call helper across files"
    );
    // boot() calls run() — local resolution
    assert!(
        r.edges
            .iter()
            .any(|e| e.src == boot && e.dst == run && e.kind == EdgeKind::Calls),
        "boot should call run locally"
    );
    // module imports helper
    assert!(
        r.edges
            .iter()
            .any(|e| e.dst == helper && e.kind == EdgeKind::Imports),
        "b.ts should import helper"
    );
}

#[test]
fn resolves_member_calls_by_type() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/members");
    let r = resolve::build(&root).unwrap();

    let service_handle = SymbolId::of("svc.ts", "Service.handle");
    let other_handle = SymbolId::of("svc.ts", "Other.handle");
    let use_typed = SymbolId::of("svc.ts", "useTyped");
    let use_new = SymbolId::of("svc.ts", "useNew");

    // distinct ids for same-named methods on different classes
    assert_ne!(service_handle, other_handle);

    // typed param `s: Service` → s.handle() resolves to Service.handle only
    let typed_targets: Vec<_> = r
        .edges
        .iter()
        .filter(|e| e.src == use_typed && e.kind == EdgeKind::Calls)
        .map(|e| e.dst)
        .collect();
    assert!(typed_targets.contains(&service_handle));
    assert!(
        !typed_targets.contains(&other_handle),
        "typed receiver must not hit the other class's method"
    );

    // A one-line method calling the same-named method of another class. The
    // definition-header guard (for languages where `def f(x)` parses as a call)
    // must not swallow it just because it shares the definition's line.
    let inline_handle = SymbolId::of("svc.ts", "Inline.handle");
    assert!(
        r.edges.iter().any(|e| e.src == inline_handle
            && e.dst == service_handle
            && e.kind == EdgeKind::Calls),
        "a one-line Inline.handle calling s.handle() should still reach Service.handle"
    );

    // `new Service().handle()` resolves to Service.handle
    assert!(r
        .edges
        .iter()
        .any(|e| e.src == use_new && e.dst == service_handle && e.kind == EdgeKind::Calls));
}

#[test]
fn resolves_gleam_same_module_and_qualified_calls() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/gleam");
    let r = resolve::build(&root).unwrap();

    let scrub = "src/nande_ingest/scrub.gleam";
    let processor = "src/nande_ingest/processor.gleam";
    let payload = SymbolId::of(scrub, "payload");
    let luhn = SymbolId::of(scrub, "luhn");
    let process = SymbolId::of(processor, "process");

    // same-module unqualified call: payload() -> luhn()
    assert!(
        r.edges
            .iter()
            .any(|e| e.src == payload && e.dst == luhn && e.kind == EdgeKind::Calls),
        "payload should call luhn in the same module"
    );

    // cross-module qualified call: process() -> scrub.payload()
    assert!(
        r.edges
            .iter()
            .any(|e| e.src == process && e.dst == payload && e.kind == EdgeKind::Calls),
        "process should call scrub.payload across modules"
    );

    // the qualifying import lands as an Imports edge on the module
    assert!(
        r.edges.iter().any(|e| e.kind == EdgeKind::Imports
            && r.nodes
                .iter()
                .any(|n| n.id == e.dst && n.module_path == scrub)),
        "processor should import the scrub module"
    );
}

#[test]
fn incremental_matches_full_and_reuses_cache() {
    use std::collections::HashMap;
    let root = fixture();

    // full build
    let full = resolve::build(&root).unwrap();

    // first incremental (cold cache) then second (warm cache)
    let roots = std::slice::from_ref(&root);
    let cold = resolve::build_incremental(roots, &HashMap::new()).unwrap();
    let cache: HashMap<_, _> = cold
        .files
        .iter()
        .map(|f| (f.module_path.clone(), f.clone()))
        .collect();
    let warm = resolve::build_incremental(roots, &cache).unwrap();

    // incremental result is identical to a full rebuild
    assert_eq!(full.nodes.len(), warm.result.nodes.len());
    assert_eq!(full.edges.len(), warm.result.edges.len());

    // warm run reused every cached extract (no re-parse)
    assert_eq!(warm.stats.unchanged, warm.result.files_indexed);
    assert_eq!(warm.stats.added, 0);
    assert_eq!(warm.stats.changed, 0);
}

#[test]
fn resolves_tsconfig_path_alias() {
    // fixture tsconfig uses `@app/*` → `src/*`, with a comment + trailing commas (JSONC)
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tsconfig");
    let r = resolve::build(&root).unwrap();

    let helper = SymbolId::of("src/util.ts", "helper");
    let run = SymbolId::of("src/main.ts", "run");

    // import "@app/util" resolved through the alias → run() calls helper()
    assert!(
        r.edges
            .iter()
            .any(|e| e.src == run && e.dst == helper && e.kind == EdgeKind::Calls),
        "aliased import @app/util should resolve so run calls helper"
    );
}

#[test]
fn multi_root_merges_and_namespaces() {
    let a = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/proj");
    let b = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/members");
    let roots = vec![a, b];
    let r = resolve::build_incremental(&roots, &std::collections::HashMap::new()).unwrap();

    assert_eq!(r.roots.len(), 2);
    // module paths are namespaced by root tag (dir name) so both repos coexist
    assert!(r
        .result
        .nodes
        .iter()
        .any(|n| n.module_path.starts_with("proj/")));
    assert!(r
        .result
        .nodes
        .iter()
        .any(|n| n.module_path.starts_with("members/")));
    // symbols from both roots are present
    assert!(r.result.nodes.iter().any(|n| n.name == "helper"));
    assert!(r.result.nodes.iter().any(|n| n.name == "Service"));
}

/// TS document → GraphQL operation → Absinthe root field → Elixir resolver,
/// including the `import_fields` hop every real Absinthe schema uses. The
/// same-named field on `object :player` must NOT be linked: it isn't a root
/// field, and before scoping it collided with the root one.
#[test]
fn links_graphql_operations_to_root_field_resolvers() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/crossservice");
    let indexed = resolve::build_incremental(
        std::slice::from_ref(&root),
        &std::collections::HashMap::new(),
    )
    .unwrap();
    // cross-service linking is its own pass over the built graph (as in `ripple index`)
    let r = resolve::link_cross_service(&indexed.files, &indexed.result.nodes);

    let page = SymbolId::module("page.ts");
    let me = SymbolId::of("resolver.ex", "me");
    let follow = SymbolId::of("resolver.ex", "follow");
    let decoy = SymbolId::of("resolver.ex", "decoy");

    let targets: Vec<SymbolId> = r
        .edges
        .iter()
        .filter(|e| e.src == page && e.kind == EdgeKind::GraphqlCall)
        .map(|e| e.dst)
        .collect();

    assert!(
        targets.contains(&me),
        "query CurrentPlayer should reach the imported root field's resolver"
    );
    assert!(
        targets.contains(&follow),
        "mutation FollowPlayer should reach its resolver"
    );
    assert!(
        !targets.contains(&decoy),
        "a same-named field on object :player is not a root field and must not be linked"
    );

    // unambiguous match → full confidence, not split
    let conf = r
        .edges
        .iter()
        .find(|e| e.src == page && e.dst == me && e.kind == EdgeKind::GraphqlCall)
        .map(|e| e.confidence)
        .unwrap();
    assert!(
        (conf - 0.9).abs() < f32::EPSILON,
        "expected 0.9, got {conf}"
    );
}

/// Two imported objects declaring the same root field: both candidates are kept
/// and share the confidence, rather than one silently winning the key.
#[test]
fn ambiguous_root_field_splits_confidence() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/crossservice");
    let indexed = resolve::build_incremental(
        std::slice::from_ref(&root),
        &std::collections::HashMap::new(),
    )
    .unwrap();
    let r = resolve::link_cross_service(&indexed.files, &indexed.result.nodes);

    let page = SymbolId::module("page.ts");
    let legacy = SymbolId::of("resolver.ex", "legacy");

    // `query Duplicated` matches both :player_queries and :legacy_queries
    let legacy_edge = r
        .edges
        .iter()
        .find(|e| e.src == page && e.dst == legacy && e.kind == EdgeKind::GraphqlCall)
        .expect("ambiguous candidate should still be linked");
    assert!(
        (legacy_edge.confidence - 0.45).abs() < 1e-6,
        "2 candidates should halve confidence, got {}",
        legacy_edge.confidence
    );
}

/// Elixir definitions are macro calls, so local calls need the ref pipeline plus
/// two guards: a definition's own name in its header is not a call to itself, and
/// clauses of a multi-clause function are not calls to each other.
#[test]
fn resolves_elixir_local_calls() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/elixir");
    let r = resolve::build(&root).unwrap();

    let get_player = SymbolId::of("players.ex", "get_player");
    let list_players = SymbolId::of("players.ex", "list_players");
    let normalize = SymbolId::of("players.ex", "normalize");
    let fetch = SymbolId::of("players.ex", "fetch");
    let kind = SymbolId::of("players.ex", "kind");
    let countdown = SymbolId::of("players.ex", "countdown");

    let calls: Vec<(SymbolId, SymbolId)> = r
        .edges
        .iter()
        .filter(|e| e.kind == EdgeKind::Calls)
        .map(|e| (e.src, e.dst))
        .collect();

    // piped local calls resolve, including to a private helper
    assert!(
        calls.contains(&(get_player, normalize)),
        "get_player |> normalize"
    );
    assert!(calls.contains(&(get_player, fetch)), "get_player |> fetch");
    assert!(
        calls.contains(&(list_players, normalize)),
        "list_players |> normalize"
    );

    // A typespec names types, not call sites. Its refs sit outside any function,
    // so they would attach to whatever encloses them — the `defmodule` node.
    let defmodule = SymbolId::of("players.ex", "App.Players");
    for (dst, what) in [
        (get_player, "@spec get_player(String.t())"),
        (normalize, "@type ... normalize(term())"),
    ] {
        assert!(
            !calls.contains(&(defmodule, dst)),
            "{what} must not be a call site"
        );
    }

    // the whole graph for this fixture, so new noise can't slip in unnoticed
    assert_eq!(
        calls.len(),
        3,
        "expected exactly the 3 real local calls, got {calls:?}"
    );

    // no definition-header artifacts: no self-edges, no clause-to-clause edges
    assert!(
        !calls.iter().any(|(s, d)| s == d),
        "a definition must not call itself: {calls:?}"
    );
    for sym in [kind, countdown] {
        assert!(
            !calls.contains(&(sym, sym)),
            "multi-clause function linked to its own clauses"
        );
    }
}

/// Dependencies and build output are not this repo's code. Indexing them drowns
/// the graph: on a real Elixir umbrella `deps/` held 2176 source files against the
/// project's 762, three quarters of the call graph.
#[test]
fn skips_dependency_and_build_directories() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ignored");
    let r = resolve::build(&root).unwrap();

    let names: Vec<&str> = r.nodes.iter().map(|n| n.name.as_str()).collect();
    assert!(
        names.contains(&"appOwnCode"),
        "the repo's own code is indexed"
    );
    assert!(
        !names.contains(&"vendoredLibraryCode"),
        "deps/ must not be indexed: {names:?}"
    );
    assert!(
        !names.contains(&"buildOutputCode"),
        "_build/ must not be indexed: {names:?}"
    );
}

/// `link` used to place each binding by rescanning every definition in its file,
/// once per reference — cubic in a file's size. A 187k-line generated bundle in an
/// indexed repo turned that into an index that never finished (#127); 800
/// definitions in one file took minutes. The bound is loose on purpose: it is
/// there to catch a return to superlinear, not to measure a machine.
#[test]
fn links_a_large_generated_file_in_linear_time() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir(root.join("src")).unwrap();
    let mut src = String::new();
    for i in 0..800 {
        src.push_str(&format!(
            "class C{i} {{ m{i}(v: number) {{ return v; }} }}\n\
             export function f{i}(a: number) {{\n  const x{i} = new C{i}();\n  return x{i}.m{i}(a);\n}}\n"
        ));
    }
    std::fs::write(root.join("src/bundle.ts"), src).unwrap();

    let start = std::time::Instant::now();
    let r = resolve::build(root).unwrap();
    let elapsed = start.elapsed();

    let calls = r.edges.iter().filter(|e| e.kind == EdgeKind::Calls).count();
    assert!(calls >= 800, "every typed receiver still resolves: {calls}");
    assert!(
        elapsed < std::time::Duration::from_secs(60),
        "linking 800 definitions took {elapsed:?}"
    );
}

/// A repo's own `.gitignore` is the only place that knows `.output/` and
/// `storybook-static/` are build output. Without it their bundles are indexed as
/// source, which on one TanStack repo meant 812 of 1862 indexed files were
/// generated (#126, #127).
#[test]
fn honours_gitignore() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    // `ignore` applies gitignore rules only inside a git repo, and it decides that
    // by looking for `.git` — an empty one is enough, no history needed
    std::fs::create_dir(root.join(".git")).unwrap();
    std::fs::write(root.join(".gitignore"), "/generated\nstorybook-static\n").unwrap();
    for (dir, name) in [
        ("src", "appOwnCode"),
        ("generated", "generatedBundleCode"),
        ("storybook-static/assets", "storybookBundleCode"),
    ] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
        std::fs::write(
            root.join(dir).join("mod.ts"),
            format!("export function {name}() {{ return 1; }}\n"),
        )
        .unwrap();
    }

    let r = resolve::build(root).unwrap();
    let names: Vec<&str> = r.nodes.iter().map(|n| n.name.as_str()).collect();
    assert!(
        names.contains(&"appOwnCode"),
        "own code is indexed: {names:?}"
    );
    assert!(
        !names.contains(&"generatedBundleCode"),
        "an ignored directory must not be indexed: {names:?}"
    );
    assert!(
        !names.contains(&"storybookBundleCode"),
        "an ignored directory must not be indexed by a bare-name rule: {names:?}"
    );
}

/// Elixir `import Mod` lets a bare call cross a module boundary — the class of
/// edge `eval --oracle lsp` showed ripple was missing entirely.
#[test]
fn resolves_bare_calls_through_an_elixir_import() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/elixir_import");
    let indexed = resolve::build_incremental(
        std::slice::from_ref(&root),
        &std::collections::HashMap::new(),
    )
    .unwrap();
    let cross = resolve::link_cross_service(&indexed.files, &indexed.result.nodes);

    let run = SymbolId::of("importer.ex", "run");
    let prefers_local = SymbolId::of("importer.ex", "prefers_local");
    let helper_fun = SymbolId::of("helpers.ex", "helper_fun");
    let imported_shadowed = SymbolId::of("helpers.ex", "shadowed");

    let calls: Vec<(SymbolId, SymbolId)> = cross
        .edges
        .iter()
        .filter(|e| e.kind == EdgeKind::Calls)
        .map(|e| (e.src, e.dst))
        .collect();

    assert!(
        calls.contains(&(run, helper_fun)),
        "bare helper_fun() should reach the imported module: {calls:?}"
    );
    assert!(
        !calls.contains(&(prefers_local, imported_shadowed)),
        "a local definition of the same name must win over the import"
    );
    assert_eq!(cross.imported, 1, "exactly one call resolved via import");
}

/// `Uploader.delete(...)` where `delete` comes from `use Waffle.Definition`: the
/// module defines no `delete`, so the call used to produce no edge at all and the
/// uploader read as unused. It now reaches the module, below a resolved call.
#[test]
fn a_qualified_call_to_an_injected_function_reaches_the_module() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/elixir_injected");
    let indexed = resolve::build_incremental(
        std::slice::from_ref(&root),
        &std::collections::HashMap::new(),
    )
    .unwrap();
    let cross = resolve::link_cross_service(&indexed.files, &indexed.result.nodes);

    let remove = SymbolId::of("caller.ex", "remove");
    let dir = SymbolId::of("caller.ex", "dir");
    let uploader = SymbolId::of("uploader.ex", "App.Uploader");
    let storage_dir = SymbolId::of("uploader.ex", "storage_dir");
    let calls: Vec<(SymbolId, SymbolId, f32)> = cross
        .edges
        .iter()
        .filter(|e| e.kind == EdgeKind::Calls)
        .map(|e| (e.src, e.dst, e.confidence))
        .collect();

    let to_module: Vec<_> = calls.iter().filter(|c| c.1 == uploader).collect();
    assert_eq!(to_module.len(), 1, "only the injected call: {calls:?}");
    assert_eq!(to_module[0].0, remove);
    assert!(to_module[0].2 < 0.9, "priced below a resolved call");
    assert!(
        calls.iter().any(|c| c.0 == dir && c.1 == storage_dir),
        "a defined function is still the target: {calls:?}"
    );
    assert_eq!(
        calls.len(),
        2,
        "a call into a non-project module adds nothing"
    );
}

/// Struct fields became symbols, and a field routinely shares its name with the
/// getter beside it. Nothing filtered call targets by kind, so `plan()` matched the
/// field too and the real edge kept only half its confidence — 26 call edges in
/// ripple's own tree fell from 0.95 to 0.475 against something that cannot be called.
#[test]
fn a_field_is_not_a_candidate_for_a_bare_call() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rust_field_call");
    let r = resolve::build(&root).unwrap();

    let run = SymbolId::of("lib.rs", "run");
    let func = SymbolId::of("lib.rs", "plan");
    let field = SymbolId::of("lib.rs", "Config.plan");

    let calls: Vec<(SymbolId, f32)> = r
        .edges
        .iter()
        .filter(|e| e.src == run && e.kind == EdgeKind::Calls)
        .map(|e| (e.dst, e.confidence))
        .collect();

    assert!(
        !calls.iter().any(|(dst, _)| *dst == field),
        "the field `Config.plan` cannot be invoked, so `plan()` must not reach it: {calls:?}"
    );
    let conf = calls
        .iter()
        .find(|(dst, _)| *dst == func)
        .map(|(_, c)| *c)
        .expect("`plan()` should reach the function `plan`");
    assert!(
        conf > 0.9,
        "one callable candidate means undivided confidence, got {conf}"
    );
}

/// Rust reaches other modules through paths, so resolving only same-file names left
/// `impact` blind on any Rust project — it reported zero dependents for functions
/// used across crates, including ripple's own.
#[test]
fn resolves_rust_path_calls() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rust_paths");
    let r = resolve::build(&root).unwrap();

    let run = SymbolId::of("app.rs", "run");
    let client_new = SymbolId::of("store.rs", "Client::new");
    let local_new = SymbolId::of("app.rs", "Local::new");
    let helper = SymbolId::of("store.rs", "helper");

    let targets: Vec<SymbolId> = r
        .edges
        .iter()
        .filter(|e| e.src == run && e.kind == EdgeKind::Calls)
        .map(|e| e.dst)
        .collect();

    assert!(
        targets.contains(&client_new),
        "Client::new() should reach the `new` defined on Client: {targets:?}"
    );
    assert!(
        targets.contains(&helper),
        "store::helper(1) should reach helper across the module"
    );
    assert!(
        targets.contains(&local_new),
        "Local::new() should reach this file's own Local::new"
    );
    // `HashMap::new()` is a type we don't define: a capitalized qualifier must
    // resolve to its owner or to nothing. Falling back on the bare name linked
    // every collection constructor to an unrelated `new` (769 false edges on
    // ripple's own repo).
    let news: Vec<SymbolId> = targets
        .iter()
        .filter(|t| **t == client_new || **t == local_new)
        .copied()
        .collect();
    assert_eq!(
        news.len(),
        2,
        "exactly the two `new`s we call, nothing dragged in by HashMap::new()"
    );
}

/// Rust methods were indexed as plain functions, and member-call resolution keys off
/// `NodeKind::Method`, so `site.step()` and `self.tick()` linked to nothing and
/// `impact` on any method was empty (#138).
#[test]
fn rust_method_calls_reach_their_methods() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rust_methods");
    let r = resolve::build(&root).unwrap();
    let calls = |src: SymbolId| -> Vec<SymbolId> {
        r.edges
            .iter()
            .filter(|e| e.src == src && e.kind == EdgeKind::Calls)
            .map(|e| e.dst)
            .collect()
    };

    let run = calls(SymbolId::of("app.rs", "run"));
    assert!(
        run.contains(&SymbolId::of("site.rs", "Site::step")),
        "{run:?}"
    );
    assert!(
        run.contains(&SymbolId::of("site.rs", "Site::stream")),
        "{run:?}"
    );

    let step = calls(SymbolId::of("site.rs", "Site::step"));
    assert_eq!(
        step,
        vec![SymbolId::of("site.rs", "Site::tick")],
        "self.tick()"
    );

    let kind = |q: &str| {
        r.nodes
            .iter()
            .find(|n| n.id == SymbolId::of("site.rs", q))
            .map(|n| n.kind)
    };
    assert_eq!(kind("Site::step"), Some(NodeKind::Method));
    assert_eq!(
        kind("Stream::stream"),
        Some(NodeKind::Method),
        "a required trait method"
    );
}

/// A `macro_rules!` macro is a symbol, and a call in its template belongs to it.
/// With no definition around the template, its calls fell back to the file node:
/// axum's `into_response.rs` had 176 `Calls` edges from the file itself (#177, #178).
#[test]
fn a_call_in_a_macro_template_belongs_to_the_macro() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("Cargo.toml"), "[package]\nname = \"m\"\n").unwrap();
    std::fs::create_dir_all(tmp.path().join("src")).unwrap();
    std::fs::write(
        tmp.path().join("src/lib.rs"),
        "pub fn emit(x: u32) -> u32 {\n    x\n}\n\n\
         macro_rules! log_it {\n    ($x:expr) => {\n        emit($x)\n    };\n}\n\n\
         pub fn uses() -> u32 {\n    log_it!(1)\n}\n",
    )
    .unwrap();

    let r = resolve::build(tmp.path()).unwrap();
    let log_it = SymbolId::of("src/lib.rs", "log_it");
    let node = r
        .nodes
        .iter()
        .find(|n| n.id == log_it)
        .expect("the macro is a symbol");
    assert_eq!(node.kind, NodeKind::Function);
    assert_eq!((node.span.start_line, node.span.end_line), (5, 9));
    let callers: Vec<SymbolId> = r
        .edges
        .iter()
        .filter(|e| e.kind == EdgeKind::Calls && e.dst == SymbolId::of("src/lib.rs", "emit"))
        .map(|e| e.src)
        .collect();
    assert_eq!(callers, vec![log_it], "the template's call, not the file's");
}

/// A macro's arguments are a token tree, so a call that only ever happens inside
/// `assert!`/`assert_eq!` produced no edge and review marked the function untested
/// (#150).
#[test]
fn rust_calls_inside_macro_arguments_link() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rust_macro_calls");
    let r = resolve::build(&root).unwrap();
    let calls = |src: SymbolId| -> Vec<(SymbolId, f32)> {
        r.edges
            .iter()
            .filter(|e| e.src == src && e.kind == EdgeKind::Calls)
            .map(|e| (e.dst, e.confidence))
            .collect()
    };

    let test = calls(SymbolId::of("lib.rs", "parses"));
    let parse = SymbolId::of("lib.rs", "parse");
    let new = SymbolId::of("lib.rs", "Parser::new");
    assert!(test.iter().any(|(d, _)| *d == parse), "{test:?}");
    assert!(test.iter().any(|(d, _)| *d == new), "{test:?}");
    // `Parser::new()` is one qualified call, not also a bare `new()`
    assert_eq!(
        test.iter().filter(|(d, _)| *d == new).count(),
        1,
        "{test:?}"
    );

    let check = calls(SymbolId::of("lib.rs", "check"));
    assert!(
        check
            .iter()
            .any(|(d, _)| *d == SymbolId::of("lib.rs", "self_check")),
        "{check:?}"
    );

    // an identifier before a brace group is a condition or a struct literal, not
    // a call: `if parse { … }` named the bool, not `fn parse` (#198)
    let describe = calls(SymbolId::of("lib.rs", "describe"));
    assert!(describe.is_empty(), "{describe:?}");
}

/// A name shared across languages is a coincidence, and a call through a stdlib
/// package (`os.ReadFile`) names that package. Both used to fall back to every
/// same-named method in the repo (#134).
#[test]
fn calls_do_not_resolve_across_languages_or_through_unindexed_packages() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cross_lang");
    let r = resolve::build(&root).unwrap();
    let calls = |src: SymbolId| -> Vec<SymbolId> {
        r.edges
            .iter()
            .filter(|e| e.src == src && e.kind == EdgeKind::Calls)
            .map(|e| e.dst)
            .collect()
    };
    let rust = calls(SymbolId::of("client.rs", "run"));
    assert!(
        !rust.contains(&SymbolId::of("JndiLookup.java", "JndiLookup.lookup")),
        "{rust:?}"
    );
    let go = calls(SymbolId::of("fs/manifest.go", "readDeps"));
    assert!(
        go.is_empty(),
        "os.ReadFile is stdlib, not HookFS.ReadFile: {go:?}"
    );
}

/// A function brought in from another workspace crate with `use` and then called
/// bare had no caller edge, and a type imported that way had no importer (#133,
/// #146). The crate is found from its `Cargo.toml`, the name below its root.
#[test]
fn rust_use_binds_names_across_workspace_crates() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rust_workspace");
    let r = resolve::build(&root).unwrap();
    let main = SymbolId::of("cli/src/main.rs", "main");
    let parse_file = SymbolId::of("lock/src/lib.rs", "parse_file");
    let disk_cache = SymbolId::of("net/src/cache.rs", "DiskCache");

    let called: Vec<(SymbolId, f32)> = r
        .edges
        .iter()
        .filter(|e| e.src == main && e.kind == EdgeKind::Calls)
        .map(|e| (e.dst, e.confidence))
        .collect();
    let conf = called
        .iter()
        .find(|(d, _)| *d == parse_file)
        .map(|(_, c)| *c)
        .unwrap_or_else(|| panic!("parse_file() through `use`: {called:?}"));
    assert!(
        conf > 0.9,
        "one candidate keeps full confidence, got {conf}"
    );

    let mut importers: Vec<SymbolId> = r
        .edges
        .iter()
        .filter(|e| e.dst == disk_cache && e.kind == EdgeKind::Imports)
        .map(|e| e.src)
        .collect();
    importers.sort_unstable();
    let mut expected = vec![
        SymbolId::module("cli/src/main.rs"),
        // the re-export itself: `pub use cache::DiskCache`
        SymbolId::module("net/src/lib.rs"),
    ];
    expected.sort_unstable();
    assert_eq!(
        importers, expected,
        "`use aegis_net::DiskCache` reaches the re-exported struct"
    );
    // `pub use cache::DiskCache` in lib.rs names the sibling module, not a crate
    assert!(
        !r.nodes
            .iter()
            .any(|n| n.kind == NodeKind::External && n.name == "cache"),
        "a local module read as an external crate"
    );
}

/// A Go package is a directory: a bare call to a function in a sibling file needs
/// no import and was dropped (#136). A same-named function in another package is
/// not in scope.
#[test]
fn go_bare_calls_reach_the_same_package() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/go_package");
    let r = resolve::build(&root).unwrap();
    let snapshot = SymbolId::of("usecase/snapshot.go", "Snapshot");
    let mut called: Vec<SymbolId> = r
        .edges
        .iter()
        .filter(|e| e.src == snapshot && e.kind == EdgeKind::Calls)
        .map(|e| e.dst)
        .collect();
    called.sort_unstable();
    let mut expected = vec![
        SymbolId::of("usecase/usage_full.go", "AnalyzeUsage"),
        SymbolId::of("usecase/usage_full.go", "helper"),
    ];
    expected.sort_unstable();
    assert_eq!(called, expected);
}

/// `export default { async fetch() {} }` is how a Cloudflare Worker is written, and
/// its test calls `worker.fetch()` through a default import. The method had no
/// owner, so the call bound to nothing and review marked it untested (#149).
#[test]
fn default_export_object_members_are_reachable() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/default_object");
    let r = resolve::build(&root).unwrap();
    let fetch = SymbolId::of("src/worker.js", "default.fetch");
    let callers: Vec<SymbolId> = r
        .edges
        .iter()
        .filter(|e| e.dst == fetch && e.kind == EdgeKind::Calls)
        .map(|e| e.src)
        .collect();
    assert_eq!(
        callers,
        vec![SymbolId::of("test/worker.test.ts", "fetchIt")]
    );
}

/// A component code-split behind `lazy(() => import("./x").then((m) => ({ default:
/// m.X })))` had no production importer and looked test-only or dead (#145).
#[test]
fn dynamic_import_then_member_is_an_import() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/lazy_import");
    let r = resolve::build(&root).unwrap();
    let editor = SymbolId::of("src/v/editor.tsx", "VRChatFieldsEditor");
    let importers: Vec<SymbolId> = r
        .edges
        .iter()
        .filter(|e| e.dst == editor && e.kind == EdgeKind::Imports)
        .map(|e| e.src)
        .collect();
    assert_eq!(
        importers,
        vec![SymbolId::module("src/index.tsx"); 2],
        "the lazy() form and the plain .then(m => m.X) form"
    );
}

#[test]
fn deterministic_build() {
    let a = resolve::build(&fixture()).unwrap();
    let b = resolve::build(&fixture()).unwrap();
    assert_eq!(a.nodes.len(), b.nodes.len());
    assert_eq!(a.edges.len(), b.edges.len());
}

/// One symbol written as several clauses keeps every definition site. Identity is
/// (path, qualified name), so the clauses share an id and used to overwrite each
/// other — leaving only one span, which silently breaks "which symbol contains this
/// line?" for everything downstream (LSP verification, review attribution).
#[test]
fn a_multi_clause_function_keeps_every_definition_site() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/elixir");
    let r = resolve::build(&root).unwrap();

    let kind: Vec<&ir::Node> = r
        .nodes
        .iter()
        .filter(|n| n.id == SymbolId::of("players.ex", "kind"))
        .collect();
    assert_eq!(kind.len(), 1, "one node per symbol, not one per clause");

    // `def kind(:admin)` on line 17, `def kind(_other)` on 18
    let spans: Vec<(u32, u32)> = kind[0]
        .definition_spans()
        .map(|s| (s.start_line, s.end_line))
        .collect();
    assert_eq!(spans, vec![(17, 17), (18, 18)]);
    assert!(kind[0].contains_line(18), "the second clause counts too");
    assert!(!kind[0].contains_line(19));
}

/// A cross-module call that sits inside no function — a module body, an ExUnit
/// `test` block — is attributed to the enclosing module instead of being dropped
/// (issue #18). Same-file resolution already did this; cross-service linking didn't,
/// so the same construct produced an edge or no edge depending on which path saw it.
#[test]
fn calls_outside_any_function_are_attributed_to_their_module() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/module_body");
    let indexed = resolve::build_incremental(
        std::slice::from_ref(&root),
        &std::collections::HashMap::new(),
    )
    .unwrap();
    // cross-module calls are linked in the cross-service pass, as in `ripple index`
    let cross = resolve::link_cross_service(&indexed.files, &indexed.result.nodes);

    let calls: Vec<(SymbolId, SymbolId)> = cross
        .edges
        .iter()
        .filter(|e| e.kind == EdgeKind::Calls)
        .map(|e| (e.src, e.dst))
        .collect();

    let me = SymbolId::of("resolver.ex", "me");
    let follow = SymbolId::of("resolver.ex", "follow");
    let legacy = SymbolId::of("resolver.ex", "legacy");
    let boot = SymbolId::of("boot.ex", "App.Boot");
    let start = SymbolId::of("boot.ex", "start");
    let boot_test = SymbolId::of("boot_test.exs", "App.BootTest");

    assert!(
        calls.contains(&(boot, me)),
        "a module-body call belongs to the module"
    );
    assert!(
        calls.contains(&(boot_test, legacy)),
        "a call in a `test` block belongs to the test module"
    );
    // and a call that *is* inside a function still names the function
    assert!(calls.contains(&(start, follow)));
    assert!(
        !calls.contains(&(boot, follow)),
        "the module must not absorb a call a function already owns"
    );
    // and the coarser edges are counted, not blended into the function-level ones
    assert_eq!(cross.file_granular, 2, "the module body and the test block");
}

/// A call inside a variable initialiser belongs to the enclosing *function*, not to
/// the variable. `const keys = new Set(collect())` captures `keys` as a definition
/// whose span contains the call, and it used to win as the innermost one — so the
/// edge named a value binding as the caller (issue #25).
#[test]
fn a_call_in_a_variable_initialiser_belongs_to_the_function() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/var_init");
    let r = resolve::build(&root).unwrap();

    let collect = SymbolId::of("keys.ts", "collect");
    let report = SymbolId::of("keys.ts", "report");
    let keys = SymbolId::of("keys.ts", "keys");

    let callers: Vec<SymbolId> = r
        .edges
        .iter()
        .filter(|e| e.kind == EdgeKind::Calls && e.dst == collect)
        .map(|e| e.src)
        .collect();

    assert_eq!(
        callers,
        vec![report],
        "the function calls it, not the const"
    );
    assert!(
        !callers.contains(&keys),
        "a value binding is not something that calls"
    );
}

/// Rendering a component is a call, an export list is still an export, and an import
/// from a `.tsx` file lands on `.ts` files too. All three had to hold before a React
/// component had any callers at all.
#[test]
fn a_rendered_component_is_a_caller() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/jsx");
    let r = resolve::build(&root).unwrap();

    let search = SymbolId::of("search.tsx", "SearchInput");
    let panel = SymbolId::of("panel.tsx", "Panel");
    let classes = SymbolId::of("util.ts", "classes");

    let calls: Vec<(SymbolId, SymbolId)> = r
        .edges
        .iter()
        .filter(|e| e.kind == EdgeKind::Calls)
        .map(|e| (e.src, e.dst))
        .collect();

    assert!(
        calls.contains(&(search, panel)),
        "<Panel /> renders it, and `export {{ Panel }}` exports it"
    );
    assert!(
        calls.contains(&(search, classes)),
        "a .tsx file importing a .ts file must resolve"
    );
}

/// An import that lands on a barrel file must follow the re-export chain: the barrel
/// defines nothing, so a direct lookup finds nothing and every consumer edge is lost
/// (issue #27 — 693 of them on one real app, through a single generated barrel).
#[test]
fn an_import_through_a_barrel_reaches_the_real_definition() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/barrel");
    let r = resolve::build(&root).unwrap();

    let render = SymbolId::of("page.ts", "render");
    let get_fragment_data = SymbolId::of("gen/masking.ts", "getFragmentData");
    let unmask = SymbolId::of("gen/masking.ts", "unmask");

    let calls: Vec<(SymbolId, SymbolId)> = r
        .edges
        .iter()
        .filter(|e| e.kind == EdgeKind::Calls)
        .map(|e| (e.src, e.dst))
        .collect();

    assert!(
        calls.contains(&(render, get_fragment_data)),
        "`export * from` passes the name through"
    );
    assert!(
        calls.contains(&(render, unmask)),
        "`export {{ unmask as reveal }} from` renames it on the way out"
    );
}

/// `import { a as b }` binds `b` to the source's `a`, and `import * as ns` binds a
/// whole module so `ns.foo()` resolves through its exports (issue #1). Both were
/// unresolvable, which silently dropped every call made through them.
#[test]
fn an_aliased_and_a_namespace_import_both_resolve() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/alias");
    let r = resolve::build(&root).unwrap();

    let run = SymbolId::of("page.ts", "run");
    let original = SymbolId::of("util.ts", "original");
    let other = SymbolId::of("util.ts", "other");

    let call = |dst: SymbolId| {
        r.edges
            .iter()
            .find(|e| e.kind == EdgeKind::Calls && e.src == run && e.dst == dst)
    };
    assert!(
        call(original).is_some(),
        "renamed('x') is a call to util.original"
    );
    let ns = call(other).expect("helpers.other('y') is a call to util.other");
    assert!(
        ns.confidence >= 0.9,
        "a namespace receiver is pinned by the import, not inferred: {}",
        ns.confidence
    );
}

/// Two functions binding the same name to different types is ordinary code, and a
/// file-wide type map sent every `client.send()` to whichever binding came last
/// (issue #2). Visibility is decided by position: the binding inside the calling
/// definition wins, module-level bindings stay visible, another function's local does
/// not leak.
#[test]
fn a_binding_is_scoped_to_the_function_that_declares_it() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/scope");
    let r = resolve::build(&root).unwrap();

    let as_admin = SymbolId::of("callers.ts", "asAdmin");
    let as_user = SymbolId::of("callers.ts", "asUser");
    let admin_send = SymbolId::of("clients.ts", "AdminClient.send");
    let user_send = SymbolId::of("clients.ts", "UserClient.send");

    // only the `send` targets: `new AdminClient()` is a call to the class as well
    let targets = |src: SymbolId| -> Vec<SymbolId> {
        r.edges
            .iter()
            .filter(|e| e.kind == EdgeKind::Calls && e.src == src)
            .filter(|e| e.dst == admin_send || e.dst == user_send)
            .map(|e| e.dst)
            .collect()
    };
    assert_eq!(
        targets(as_admin),
        vec![admin_send],
        "asAdmin's client is an AdminClient"
    );
    assert_eq!(
        targets(as_user),
        vec![user_send],
        "asUser's client is a UserClient — not whichever binding was declared last"
    );

    // `unbound` declares no `client`, and another function's local must not leak in:
    // with no type to go on this falls back to by-name candidates, split 1/N
    let unbound = SymbolId::of("callers.ts", "unbound");
    let mut got = targets(unbound);
    got.sort_by_key(|id| id.0);
    let mut both = vec![admin_send, user_send];
    both.sort_by_key(|id| id.0);
    assert_eq!(got, both, "an unbound receiver is ambiguous, not confident");
    let conf = r
        .edges
        .iter()
        .find(|e| e.kind == EdgeKind::Calls && e.src == unbound)
        .map(|e| e.confidence)
        .expect("edge");
    assert!(
        conf < 0.5,
        "two equally plausible targets must split confidence, got {conf}"
    );
}

/// A nested selection has a resolver of its own, and matching only root fields missed
/// every one (issue #22): `currentPlayer { team { … } }` must reach `team`'s resolver,
/// which is declared on `object :player`, not on the root.
#[test]
fn a_nested_selection_reaches_its_own_resolver() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/nested");
    let indexed = resolve::build_incremental(
        std::slice::from_ref(&root),
        &std::collections::HashMap::new(),
    )
    .unwrap();
    let r = resolve::link_cross_service(&indexed.files, &indexed.result.nodes);

    let page = SymbolId::module("page.ts");
    let me = SymbolId::of("resolver.ex", "me");
    let team_of = SymbolId::of("resolver.ex", "team_of");
    let reached: Vec<SymbolId> = r
        .edges
        .iter()
        .filter(|e| e.src == page && e.kind == EdgeKind::GraphqlCall)
        .map(|e| e.dst)
        .collect();

    assert!(reached.contains(&me), "the root field's resolver");
    assert!(
        reached.contains(&team_of),
        "the nested field's resolver, found by descending currentPlayer's type"
    );

    // the same selection written through a fragment: its type condition names the
    // scope directly, so `...PlayerFields` reaches the fields inside it. Most nested
    // selections in a codegen app are written this way (363 spreads on one real app).
    let via_fragment = SymbolId::module("fragment_page.ts");
    let badges = SymbolId::module("badges.ex");
    let ctx = r
        .edges
        .iter()
        .find(|e| e.src == via_fragment && e.dst == badges && e.kind == EdgeKind::GraphqlCall)
        .expect("a spread reaches the fields the fragment selects");
    // `resolve: dataloader(App.Badges)` names a context, not a function, so the honest
    // target is that module — worth less than a named resolver, and priced that way
    assert!(
        ctx.confidence < 0.9,
        "module-granular is worth less than a named function: {}",
        ctx.confidence
    );
}

/// A document may name its operation `currentPlayer` while codegen emits
/// `CurrentPlayerDocument` — the name the TypeScript side references. Keying the join on
/// the raw name lost every edge from such an operation (11 of 242 on one real frontend).
#[test]
fn an_operation_named_lowercase_still_joins() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/opcase");
    let indexed = resolve::build_incremental(
        std::slice::from_ref(&root),
        &std::collections::HashMap::new(),
    )
    .unwrap();
    let r = resolve::link_cross_service(&indexed.files, &indexed.result.nodes);

    let page = SymbolId::module("page.ts");
    let me = SymbolId::of("resolver.ex", "me");
    assert!(
        r.edges
            .iter()
            .any(|e| e.src == page && e.dst == me && e.kind == EdgeKind::GraphqlCall),
        "the page reaches the resolver despite the casing difference"
    );
}

/// The hono case from #36: a `.test.ts` file imports and calls the function it
/// tests. Nothing in the workspace ever built a `Tests` edge before, so `review`
/// called every symbol in every repo untested.
#[test]
fn a_test_file_tests_what_it_calls() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/testlink/ts");
    let indexed = resolve::build_incremental(
        std::slice::from_ref(&root),
        &std::collections::HashMap::new(),
    )
    .unwrap();
    let scopes = resolve::TestScopes::of(&indexed.files, &indexed.roots, &lang::registry());
    let tests = resolve::link_tests(&scopes, &indexed.result.edges);

    let get_path = SymbolId::of("src/util.ts", "getPath");
    let runs = SymbolId::of("src/util.test.ts", "runs");
    let fixture_fn = SymbolId::of("src/util.test.ts", "fixture");

    assert!(
        tests
            .iter()
            .any(|e| e.src == runs && e.dst == get_path && e.kind == EdgeKind::Tests),
        "the test reaches the function it calls: {:?}",
        tests.iter().map(|e| (e.src, e.dst)).collect::<Vec<_>>()
    );
    assert!(
        !tests.iter().any(|e| e.dst == fixture_fn),
        "a helper the test calls inside itself is not a tested symbol"
    );
    assert!(
        !tests.iter().any(|e| e.src == get_path),
        "nothing flows out of the file under test"
    );
    // priced off the call it rests on, never at 1.0
    let edge = tests.iter().find(|e| e.dst == get_path).unwrap();
    assert!(
        edge.confidence > 0.0 && edge.confidence < 0.8,
        "a Tests edge is an inference on top of a call: {}",
        edge.confidence
    );
}

/// Rust's unit tests live in the file under test, so no path convention can see
/// them — the `@scope.test` capture is the only signal, and this is the case that
/// proves the two mechanisms are both needed.
#[test]
fn a_cfg_test_module_tests_the_file_it_sits_in() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/testlink/rs");
    let indexed = resolve::build_incremental(
        std::slice::from_ref(&root),
        &std::collections::HashMap::new(),
    )
    .unwrap();
    let scopes = resolve::TestScopes::of(&indexed.files, &indexed.roots, &lang::registry());
    let tests = resolve::link_tests(&scopes, &indexed.result.edges);

    let real = SymbolId::of("lib.rs", "real");
    let covers = SymbolId::of("lib.rs", "covers_real");
    assert!(
        tests
            .iter()
            .any(|e| e.src == covers && e.dst == real && e.kind == EdgeKind::Tests),
        "a test and the code it tests share a file: {:?}",
        tests.iter().map(|e| (e.src, e.dst)).collect::<Vec<_>>()
    );
}

fn xrepo() -> (std::path::PathBuf, std::path::PathBuf) {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/xrepo");
    (base.join("web"), base.join("api"))
}

/// The point of indexing two repositories at once: the frontend's
/// `import { send } from "@org/api-client"` lands on the backend's source, because
/// one repo declares that package name and the other consumes it.
#[test]
fn a_workspace_package_import_crosses_roots() {
    let (web, api) = xrepo();
    let r = resolve::build_incremental(&[web, api], &std::collections::HashMap::new()).unwrap();

    let main = SymbolId::module("web/src/main.ts");
    let run = SymbolId::of("web/src/main.ts", "run");
    let send = SymbolId::of("api/src/client.ts", "send");

    // through the barrel: the package resolves to api/src/index.ts, which only
    // re-exports ./client
    let import = r
        .result
        .edges
        .iter()
        .find(|e| e.src == main && e.dst == send && e.kind == EdgeKind::Imports)
        .expect("the import crosses the repo boundary");
    let call = r
        .result
        .edges
        .iter()
        .find(|e| e.src == run && e.dst == send && e.kind == EdgeKind::Calls)
        .expect("and so does the call through it");

    // priced below an in-repo resolution: the syntax pins the target, the premise
    // that these two trees are one program does not
    for e in [import, call] {
        assert!(
            e.confidence > 0.7 && e.confidence < 0.95,
            "a cross-root edge is discounted, not free: {}",
            e.confidence
        );
    }
}

/// One root's tsconfig aliases must not resolve another root's imports: `@web/*`
/// belongs to the web repo, and `api/src/leak.ts` naming it means an external
/// dependency ripple doesn't have, not the web repo's file.
#[test]
fn a_tsconfig_alias_does_not_leak_into_another_root() {
    let (web, api) = xrepo();
    let r = resolve::build_incremental(&[web, api], &std::collections::HashMap::new()).unwrap();

    let x = SymbolId::of("web/src/util.ts", "x");
    assert!(
        !r.result.edges.iter().any(|e| e.dst == x),
        "@web/util resolved from the api root, through the web root's tsconfig"
    );
}

/// Name-guessed resolution stays inside its root. Both repos define `Dup.run`; a
/// receiver-typed call in one must not become a 1/N split across both — otherwise
/// adding a second repo silently rewrites the first one's confidences.
#[test]
fn a_same_named_method_in_another_root_is_not_a_candidate() {
    let (web, api) = xrepo();
    let r = resolve::build_incremental(&[web, api], &std::collections::HashMap::new()).unwrap();

    let caller = SymbolId::of("web/src/dup.ts", "callsDup");
    let ours = SymbolId::of("web/src/dup.ts", "Dup.run");
    let theirs = SymbolId::of("api/src/client.ts", "Dup.run");

    let targets: Vec<_> = r
        .result
        .edges
        .iter()
        .filter(|e| e.src == caller && e.kind == EdgeKind::Calls)
        .collect();
    assert_eq!(
        targets.len(),
        1,
        "one target, not one per repo: {targets:?}"
    );
    assert_eq!(targets[0].dst, ours);
    assert!(!r.result.edges.iter().any(|e| e.dst == theirs));
}

/// The regression guard for the whole global-index change: indexing a repo alone
/// and indexing it beside another must produce the same edges inside it. SymbolIds
/// differ (multi-root namespaces the module path), so compare by name.
#[test]
fn edges_inside_a_root_survive_a_second_root() {
    let proj = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/proj");
    let members = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/members");

    let named = |r: &resolve::Indexed, tag: &str| {
        let by_id: std::collections::HashMap<_, _> = r
            .result
            .nodes
            .iter()
            .map(|n| (n.id, (n.qualified_name.clone(), n.module_path.clone())))
            .collect();
        let mut out: Vec<String> = r
            .result
            .edges
            .iter()
            .filter_map(|e| {
                let (sn, sm) = by_id.get(&e.src)?;
                let (dn, dm) = by_id.get(&e.dst)?;
                // a module node's qualified name *is* its (namespaced) path, so the
                // tag has to come off both halves of the label
                let strip = |m: &str| m.strip_prefix(tag).unwrap_or(m).to_owned();
                Some(format!(
                    "{}:{} -> {}:{} {:?} {:.4}",
                    strip(sm),
                    strip(sn),
                    strip(dm),
                    strip(dn),
                    e.kind,
                    e.confidence
                ))
            })
            .filter(|line| !line.contains("members/"))
            .collect();
        out.sort();
        out
    };

    let alone = resolve::build_incremental(
        std::slice::from_ref(&proj),
        &std::collections::HashMap::new(),
    )
    .unwrap();
    let together =
        resolve::build_incremental(&[proj.clone(), members], &std::collections::HashMap::new())
            .unwrap();

    assert_eq!(
        named(&alone, ""),
        named(&together, "proj/"),
        "adding a second root changed the first one's edges"
    );
}

/// A fixture written in another language sits in the host language's test layout:
/// a Kotlin file under a Rust crate's `tests/`. Only the Kotlin adapter was asked,
/// its `src/test/` rule did not fire, and the fixture outranked production code in
/// review (#129).
#[test]
fn a_fixture_in_another_languages_test_layout_is_test_side() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/foreign_layout");
    let indexed = resolve::build_incremental(
        std::slice::from_ref(&root),
        &std::collections::HashMap::new(),
    )
    .unwrap();
    let scopes = resolve::TestScopes::of(&indexed.files, &indexed.roots, &lang::registry());
    let mut nodes = indexed.result.nodes.clone();
    resolve::mark_tests(&scopes, &mut nodes);
    let flag = |name: &str| nodes.iter().find(|n| n.name == name).map(|n| n.is_test);
    assert_eq!(flag("Util"), Some(true));
    assert_eq!(flag("real"), Some(false));
}

/// `review` could not tell a capture helper from production code, because the only
/// test signal in the graph was the `Tests` edge — and a helper the tests are built
/// from exercises nothing, so no such edge names it. `mark_tests` stamps the scopes
/// themselves, which already know better (#123).
#[test]
fn a_test_helper_that_exercises_nothing_is_still_marked_test_side() {
    let rs = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/testlink/rs");
    let indexed =
        resolve::build_incremental(std::slice::from_ref(&rs), &std::collections::HashMap::new())
            .unwrap();
    let scopes = resolve::TestScopes::of(&indexed.files, &indexed.roots, &lang::registry());
    let mut nodes = indexed.result.nodes.clone();
    resolve::mark_tests(&scopes, &mut nodes);

    let flag = |name: &str| {
        nodes
            .iter()
            .find(|n| n.name == name)
            .unwrap_or_else(|| panic!("{name} not extracted"))
            .is_test
    };
    assert!(
        flag("fixture"),
        "a helper inside the test scope is test-side"
    );
    assert!(flag("covers_real"), "so is the test itself");
    assert!(!flag("real"), "production code in the same file is not");

    // and the Tests edges on their own could not have told us: the helper tests
    // nothing, so none of them names it
    let tests = resolve::link_tests(&scopes, &indexed.result.edges);
    let fixture = SymbolId::of("lib.rs", "fixture");
    assert!(
        !tests.iter().any(|e| e.src == fixture || e.dst == fixture),
        "no Tests edge names a helper that exercises nothing"
    );
}

/// A test file's `import` is how it reaches the code it tests; without counting it
/// the test *module* stayed a dependent, so a well-tested symbol still scored
/// fanout and #42's fix only worked on the function-level caller.
#[test]
fn an_import_from_a_whole_test_file_is_also_a_test_edge() {
    let ts = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/testlink/ts");
    let indexed =
        resolve::build_incremental(std::slice::from_ref(&ts), &std::collections::HashMap::new())
            .unwrap();
    let scopes = resolve::TestScopes::of(&indexed.files, &indexed.roots, &lang::registry());
    let tests = resolve::link_tests(&scopes, &indexed.result.edges);

    let get_path = SymbolId::of("src/util.ts", "getPath");
    let test_module = SymbolId::module("src/util.test.ts");
    assert!(
        tests
            .iter()
            .any(|e| e.src == test_module && e.dst == get_path),
        "the test file itself tests what it imports"
    );

    // Rust's tests live in the file they test, so that file's module node holds
    // production code too and must not be marked test-side
    let rs = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/testlink/rs");
    let indexed =
        resolve::build_incremental(std::slice::from_ref(&rs), &std::collections::HashMap::new())
            .unwrap();
    let scopes = resolve::TestScopes::of(&indexed.files, &indexed.roots, &lang::registry());
    let tests = resolve::link_tests(&scopes, &indexed.result.edges);
    let module = SymbolId::module("lib.rs");
    assert!(
        !tests.iter().any(|e| e.src == module),
        "a file that merely contains a #[cfg(test)] mod is not a test file"
    );
}

/// Two repositories can define the same Elixir module — an umbrella split across
/// repos, a vendored copy. The FQN map kept one of them, so every edge through
/// that name silently attached to whichever file was seen last (#44).
#[test]
fn a_module_defined_in_two_roots_becomes_candidates_not_a_coin_flip() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/xrepo_ex");
    let roots = vec![base.join("consumer"), base.join("a"), base.join("b")];
    let indexed = resolve::build_incremental(&roots, &std::collections::HashMap::new()).unwrap();
    let r = resolve::link_cross_service(&indexed.files, &indexed.result.nodes);

    let show = SymbolId::of("consumer/lib/web.ex", "show");
    let in_a = SymbolId::of("a/lib/accounts.ex", "fetch");
    let in_b = SymbolId::of("b/lib/accounts.ex", "fetch");

    let targets: Vec<&ir::Edge> = r
        .edges
        .iter()
        .filter(|e| e.src == show && e.kind == EdgeKind::Calls)
        .collect();
    let hit: Vec<SymbolId> = targets.iter().map(|e| e.dst).collect();
    assert!(
        hit.contains(&in_a) && hit.contains(&in_b),
        "both, not one: {hit:?}"
    );
    for e in &targets {
        assert!(
            e.confidence < 0.5,
            "two equally plausible targets split the confidence: {}",
            e.confidence
        );
    }
}

/// The seam's proof: an HTTP boundary links with no framework knowledge in the
/// linker. A Phoenix router declares the routes, a TypeScript client calls them,
/// and both sides reduced to the same RouteKey before anything matched (#32 ph3).
#[test]
fn a_typescript_fetch_reaches_the_route_it_calls() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/http");
    let roots = vec![base.join("web"), base.join("api")];
    let indexed = resolve::build_incremental(&roots, &std::collections::HashMap::new()).unwrap();
    let r = resolve::link_cross_service(&indexed.files, &indexed.result.nodes);

    let load = SymbolId::of("web/src/client.ts", "loadUser");
    let create = SymbolId::of("web/src/client.ts", "createUser");
    let show = SymbolId::of("api/lib/user_controller.ex", "show");
    let create_action = SymbolId::of("api/lib/user_controller.ex", "create");

    let http: Vec<(SymbolId, SymbolId, f32)> = r
        .edges
        .iter()
        .filter(|e| e.kind == EdgeKind::HttpCall)
        .map(|e| (e.src, e.dst, e.confidence))
        .collect();

    // `${id}` on one side, `:id` on the other — normalized to the same Param
    assert!(
        http.iter().any(|(s, d, _)| *s == load && *d == show),
        "interpolated path should reach the parameterized route: {http:?}"
    );
    // the method is read from the options object, not assumed
    assert!(
        http.iter()
            .any(|(s, d, _)| *s == create && *d == create_action),
        "POST should reach the POST route: {http:?}"
    );
    // and a GET must not reach the POST route declared on the same path
    assert!(!http
        .iter()
        .any(|(s, d, _)| *s == load && *d == create_action));

    // a call nothing declares is counted, not invented
    assert!(
        r.unmatched_consumers >= 1,
        "the undeclared path should be reported"
    );
    // and recorded where it is, so a query can name the call and not only count it
    let lost = SymbolId::of("web/src/client.ts", "unmatched");
    assert!(
        r.unserved.iter().any(|u| u.src == lost
            && u.module_path == "web/src/client.ts"
            && u.key.to_string().ends_with("/api/v1/nothing-declares-this")),
        "the undeclared call is kept with its caller: {:?}",
        r.unserved
    );
    assert!(
        !r.unserved
            .iter()
            .any(|u| u.src == SymbolId::of("web/src/client.ts", "loadUser")),
        "a served call is not unserved"
    );

    // a file-based route declares its own path in source, and the file serves it:
    // the same matcher links it with no linker change (#52)
    let caller = SymbolId::of("web/src/client.ts", "session");
    let route_file = SymbolId::module("web/src/routes/auth/session.ts");
    assert!(
        http.iter()
            .any(|(s, d, _)| *s == caller && *d == route_file),
        "a fetch should reach the file-based route that declares it: {http:?}"
    );

    // an interpolated path pins less than a fully spelled one
    let conf = |src: SymbolId| http.iter().find(|(s, _, _)| *s == src).map(|(_, _, c)| *c);
    assert!(
        conf(load) < conf(create),
        "a template with a parameter is weaker evidence: {:?} vs {:?}",
        conf(load),
        conf(create)
    );
}

/// Python, Tier 0–2: a dotted import resolves to a file in the repository, an
/// alias binds the local name, a relative import walks from the importer, and a
/// method is qualified by its class so two `send`s stay apart.
#[test]
fn python_imports_and_methods_resolve() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/python");
    let r = resolve::build(&root).unwrap();

    let helper = SymbolId::of("pkg/util.py", "helper");
    let run = SymbolId::of("app.py", "run");
    let wrapper = SymbolId::of("sibling.py", "wrapper");
    let client_send = SymbolId::of("pkg/util.py", "Client.send");
    let server_send = SymbolId::of("pkg/util.py", "Server.send");

    assert_ne!(
        client_send, server_send,
        "a method is qualified by its class"
    );
    assert!(
        r.edges
            .iter()
            .any(|e| e.src == run && e.dst == helper && e.kind == EdgeKind::Calls),
        "`from pkg.util import helper` should resolve across files"
    );
    assert!(
        r.edges
            .iter()
            .any(|e| e.src == wrapper && e.dst == run && e.kind == EdgeKind::Calls),
        "`from .app import run` should resolve relative to the importer"
    );
    // `Client as Api` binds the alias; the import edge still points at the class
    let class = SymbolId::of("pkg/util.py", "Client");
    assert!(
        r.edges
            .iter()
            .any(|e| e.dst == class && e.kind == EdgeKind::Imports),
        "an aliased import still imports the symbol it renames"
    );
    // a call inside a method reaches a module-level function in the same file
    assert!(r
        .edges
        .iter()
        .any(|e| e.src == client_send && e.dst == helper && e.kind == EdgeKind::Calls));
}

/// Rendering a component is a call; rendering `<main>` is not — even in a file
/// that also defines a function called `main`. The capitalisation filter used to
/// be a `#match?` the engine ignored, so those elements resolved to whatever
/// shared their name: 15 invented edges on one real app (#51).
#[test]
fn an_intrinsic_element_is_not_a_call_even_when_a_symbol_shares_its_name() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/jsx");
    let r = resolve::build(&root).unwrap();

    let page = SymbolId::of("intrinsic.tsx", "Page");
    let widget = SymbolId::of("intrinsic.tsx", "Widget");
    let main = SymbolId::of("intrinsic.tsx", "main");

    assert!(
        r.edges
            .iter()
            .any(|e| e.src == page && e.dst == widget && e.kind == EdgeKind::Calls),
        "rendering a component is a call"
    );
    assert!(
        !r.edges.iter().any(|e| e.src == page && e.dst == main),
        "<main> is an element, not the function named main"
    );
}

/// `index /repo /repo/api` and `index /repo/api /repo` must describe the same
/// files the same way. Discovery gives a file to whichever root reaches it first,
/// and doing that in argv order made the module path — and therefore the SymbolId —
/// depend on the order the caller happened to type.
#[test]
fn a_nested_root_claims_its_own_files_whatever_the_argument_order() {
    let outer = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/xrepo");
    let inner = outer.join("api");

    let paths = |roots: Vec<std::path::PathBuf>| {
        let r = resolve::build_incremental(&roots, &std::collections::HashMap::new()).unwrap();
        let mut modules: Vec<String> = r
            .result
            .nodes
            .iter()
            .filter(|n| n.module_path.contains("client.ts"))
            .map(|n| n.module_path.clone())
            .collect();
        modules.sort();
        modules.dedup();
        modules
    };

    let outer_first = paths(vec![outer.clone(), inner.clone()]);
    let inner_first = paths(vec![inner, outer]);
    assert_eq!(
        outer_first, inner_first,
        "the same file must have the same module path either way"
    );
    assert!(
        outer_first.iter().all(|m| m.starts_with("api/")),
        "the innermost root owns its files: {outer_first:?}"
    );
}

/// A `<script>` block inside a host format (`.html`, and by the same seam `.vue`/
/// `.svelte`) is TypeScript: its symbols and call edges must resolve exactly as a
/// plain `.ts` file's would, at line numbers that point into the host file (#46).
#[test]
fn a_script_block_resolves_like_the_typescript_it_is() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/embedded_html");
    let r = resolve::build(&root).unwrap();

    let boot = SymbolId::of("page.html", "boot");
    let greet = SymbolId::of("util.ts", "greet");

    // the script's function is a node of the host file, at its host-file line
    let boot_node = r
        .nodes
        .iter()
        .find(|n| n.id == boot)
        .expect("boot() defined in the <script> block");
    assert_eq!(
        boot_node.span.start_line, 8,
        "the span points into page.html, not a re-based script offset"
    );

    // boot() calls greet(), imported across the region boundary from a .ts file —
    // the same Calls edge a plain .ts importer would produce
    assert!(
        r.edges
            .iter()
            .any(|e| e.src == boot && e.dst == greet && e.kind == EdgeKind::Calls),
        "boot should call greet across the html→ts import"
    );
    assert!(
        r.edges
            .iter()
            .any(|e| e.dst == greet && e.kind == EdgeKind::Imports),
        "the <script> import of greet should resolve to util.ts"
    );
}

#[test]
fn svelte_component_render_and_script_call_resolve() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/svelte");
    let r = resolve::build(&root).unwrap();

    let parent = SymbolId::of("Parent.svelte", "Parent");
    let child = SymbolId::of("Child.svelte", "Child");
    let util = SymbolId::of("util.ts", "util");

    // the SFC is a file-named component symbol, minted by the adapter (#47)
    assert!(
        r.nodes
            .iter()
            .any(|n| n.id == parent && n.kind == ir::NodeKind::Component),
        "Parent.svelte is a Component symbol"
    );

    // <Child /> in Parent's markup renders Child.svelte — a call across the import
    assert!(
        r.edges
            .iter()
            .any(|e| e.src == parent && e.dst == child && e.kind == EdgeKind::Calls),
        "Parent should render (call) Child across the .svelte import"
    );

    // util() in Parent's <script> block calls util.ts — the TS region resolves as a
    // plain .ts importer would, and the call attributes to the component (#46)
    assert!(
        r.edges
            .iter()
            .any(|e| e.src == parent && e.dst == util && e.kind == EdgeKind::Calls),
        "Parent's script should call util across the region→ts import"
    );
    assert!(
        r.edges
            .iter()
            .any(|e| e.dst == util && e.kind == EdgeKind::Imports),
        "the <script> import of util should resolve to util.ts"
    );
}

#[test]
fn vue_component_render_and_script_call_resolve() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/vue");
    let r = resolve::build(&root).unwrap();

    let parent = SymbolId::of("Parent.vue", "Parent");
    let child = SymbolId::of("Child.vue", "Child");
    let util = SymbolId::of("util.ts", "util");

    assert!(
        r.nodes
            .iter()
            .any(|n| n.id == parent && n.kind == ir::NodeKind::Component),
        "Parent.vue is a Component symbol"
    );
    // <Child /> in the template renders Child.vue — a call across the .vue import
    assert!(
        r.edges
            .iter()
            .any(|e| e.src == parent && e.dst == child && e.kind == EdgeKind::Calls),
        "Parent should render (call) Child across the .vue import"
    );
    // util() in <script setup> calls util.ts, and attributes to the component (#46)
    assert!(
        r.edges
            .iter()
            .any(|e| e.src == parent && e.dst == util && e.kind == EdgeKind::Calls),
        "Parent's script should call util across the region→ts import"
    );
    assert!(
        r.edges
            .iter()
            .any(|e| e.dst == util && e.kind == EdgeKind::Imports),
        "the <script> import of util should resolve to util.ts"
    );
}

#[test]
fn go_intra_module_package_call_resolves_locally() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/gomod");
    let r = resolve::build(&root).unwrap();

    let run = SymbolId::of("main.go", "run");
    let load = SymbolId::of("config/manifest.go", "Load");

    // the package's def is a real Function, not an External stub
    assert!(
        r.nodes
            .iter()
            .any(|n| n.id == load && n.kind == ir::NodeKind::Function),
        "config.Load is the local def"
    );
    assert!(
        !r.nodes.iter().any(|n| n.kind == ir::NodeKind::External),
        "no External node minted for the self-import example.com/app/config"
    );
    // run() calls config.Load() across the module-path import, resolved to the local def
    assert!(
        r.edges
            .iter()
            .any(|e| e.src == run && e.dst == load && e.kind == EdgeKind::Calls),
        "run should call config.Load across the intra-module import (#85)"
    );
}

/// A graphql-codegen client-preset consumer: the operation is an inline
/// `graphql(`query CurrentPlayer { … }`)` with no `<Name>Document` identifier and
/// no `.gql` file. It must still link to the Absinthe resolver, with the file that
/// runs the query as the edge source — not generated code.
#[test]
fn client_preset_inline_operation_links_to_resolver() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/gqlpreset");
    let indexed = resolve::build_incremental(
        std::slice::from_ref(&root),
        &std::collections::HashMap::new(),
    )
    .unwrap();
    let r = resolve::link_cross_service(&indexed.files, &indexed.result.nodes);

    let client = SymbolId::module("client.tsx");
    let me = SymbolId::of("resolver.ex", "me");

    assert!(
        r.edges
            .iter()
            .any(|e| e.src == client && e.dst == me && e.kind == EdgeKind::GraphqlCall),
        "inline graphql(`query CurrentPlayer`) should link client.tsx → PlayerResolver.me"
    );
}

/// A JavaScript (`.js`) ESM file must bind the same External nodes a `.ts` file
/// does — the TSX grammar is a superset, so JS was only ever invisible because its
/// extension matched no adapter (#81).
#[test]
fn javascript_esm_import_binds_external_nodes() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/jsdep");
    let r = resolve::build(&root).unwrap();

    let dep = SymbolId::of("urql", "urql");
    let use_query = SymbolId::of("urql", "urql.useQuery");
    let app = SymbolId::of("app.js", "app");

    assert!(
        r.nodes
            .iter()
            .any(|n| n.id == dep && n.kind == ir::NodeKind::External),
        "the package dep node is bound for a .js import"
    );
    assert!(
        r.nodes
            .iter()
            .any(|n| n.id == use_query && n.kind == ir::NodeKind::External),
        "the imported symbol is bound as an External"
    );
    // app() calls the imported useQuery — a real Calls edge onto the External symbol
    assert!(
        r.edges
            .iter()
            .any(|e| e.src == app && e.dst == use_query && e.kind == EdgeKind::Calls),
        "app should call the imported useQuery"
    );
}

/// CommonJS `require` binds the same External nodes ESM `import` does — named
/// destructure, aliased destructure, and a whole-module namespace bind (#93).
#[test]
fn commonjs_require_binds_external_nodes() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cjsdep");
    let r = resolve::build(&root).unwrap();
    let app = SymbolId::of("app.js", "app");

    let calls_to = |dep: &str, sym: &str| {
        let dst = SymbolId::of(dep, &format!("{dep}.{sym}"));
        r.edges
            .iter()
            .any(|e| e.src == app && e.dst == dst && e.kind == EdgeKind::Calls)
    };

    // const { useQuery } = require('urql')  → useQuery() calls urql.useQuery
    assert!(calls_to("urql", "useQuery"), "named destructure require");
    // const { render: renderIt } = require('react-dom')  → renderIt() calls react-dom.render
    assert!(
        calls_to("react-dom", "render"),
        "aliased destructure binds the source name"
    );
    // const lodash = require('lodash'); lodash.map()  → member call on the namespace
    assert!(calls_to("lodash", "map"), "namespace bind + member call");
}

/// `self.method()` scopes to the enclosing class, not every same-named method in
/// sibling classes. Needs both the `self`→This receiver classification and a
/// kind-agnostic `class_of` (a Python method can collapse to Function-kind). Found
/// dogfooding a Python OOP codebase where `self.request()` sprayed across classes.
#[test]
fn python_self_method_scopes_to_enclosing_class() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pyself");
    let r = resolve::build(&root).unwrap();

    let get = SymbolId::of("m.py", "Client.get");
    let client_request = SymbolId::of("m.py", "Client.request");
    let async_request = SymbolId::of("m.py", "AsyncClient.request");

    let calls: Vec<_> = r
        .edges
        .iter()
        .filter(|e| e.src == get && e.kind == EdgeKind::Calls)
        .map(|e| e.dst)
        .collect();
    assert!(
        calls.contains(&client_request),
        "self.request() reaches its own class's request"
    );
    assert!(
        !calls.contains(&async_request),
        "self.request() must NOT reach the sibling class's request"
    );
}

/// Java, Tier 0–2: a dotted `import com.example.Util` resolves to the class file
/// under the conventional source root, and the static call `Util.helper(n)`
/// through that import reaches `Util.helper` — a method qualified by its class.
#[test]
fn java_import_and_static_call_resolve_across_files() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/java");
    let r = resolve::build(&root).unwrap();

    let util = SymbolId::of("src/main/java/com/example/Util.java", "Util");
    let helper = SymbolId::of("src/main/java/com/example/Util.java", "Util.helper");
    let run = SymbolId::of("src/main/java/com/example/App.java", "App.run");

    assert!(
        r.nodes.iter().any(|n| n.id == helper && n.name == "helper"),
        "a method is qualified by its declaring class"
    );
    assert!(
        r.edges
            .iter()
            .any(|e| e.dst == util && e.kind == EdgeKind::Imports),
        "`import com.example.Util` should resolve to the class under the source root"
    );
    assert!(
        r.edges
            .iter()
            .any(|e| e.src == run && e.dst == helper && e.kind == EdgeKind::Calls),
        "`Util.helper(n)` should reach Util.helper across files"
    );
}

/// #105 + #120 for Java. A parameter, a field and a `new`-initialised local all
/// write their type down, so `u.send(n)` pins `Util.send` across files instead of
/// splitting with the same-named `Rival.send`; and the bare `trim(n)` inside
/// `Util.send` means `this.trim()`, so it reaches `Util.trim`, not `Rival.trim`.
#[test]
fn java_typed_receivers_and_self_calls_pin_the_right_class() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/java");
    let r = resolve::build(&root).unwrap();

    let app = "src/main/java/com/example/App.java";
    let util_file = "src/main/java/com/example/Util.java";
    let util_send = SymbolId::of(util_file, "Util.send");
    let rival_send = SymbolId::of(util_file, "Rival.send");
    let util_trim = SymbolId::of(util_file, "Util.trim");
    let rival_trim = SymbolId::of(util_file, "Rival.trim");

    let confs = |src: SymbolId, dst: SymbolId| -> Vec<f32> {
        r.edges
            .iter()
            .filter(|e| e.src == src && e.dst == dst && e.kind == EdgeKind::Calls)
            .map(|e| e.confidence)
            .collect()
    };
    for caller in ["App.viaParam", "App.viaField", "App.viaLocal"] {
        let src = SymbolId::of(app, caller);
        assert_eq!(confs(src, util_send), [0.85], "{caller} types its receiver");
        assert!(
            confs(src, rival_send).is_empty(),
            "{caller} must not reach the same-named method of another class"
        );
    }
    assert_eq!(
        confs(util_send, util_trim),
        [0.9],
        "bare `trim(n)` inside Util.send is `this.trim()` (#120)"
    );
    assert!(
        confs(util_send, rival_trim).is_empty(),
        "and never Rival.trim"
    );

    // and the fallback is untouched: a receiver whose type is not written down
    // still reaches both same-named methods, honestly split 1/N
    let unknown = SymbolId::of(app, "App.viaUnknown");
    assert_eq!(confs(unknown, util_send), [0.3]);
    assert_eq!(confs(unknown, rival_send), [0.3]);
}

/// Kotlin, Tier 0–2: `import com.example.Util` maps the dotted path to
/// `com/example/Util.kt` under the source root, and a member call on an instance
/// of the imported class reaches `Util.send` in that file.
#[test]
fn kotlin_import_and_member_call_resolve_across_files() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/kotlin");
    let r = resolve::build(&root).unwrap();

    let util = SymbolId::of("src/main/kotlin/com/example/Util.kt", "Util");
    let send = SymbolId::of("src/main/kotlin/com/example/Util.kt", "Util.send");
    let helper = SymbolId::of("src/main/kotlin/com/example/Util.kt", "helper");
    let run = SymbolId::of("src/main/kotlin/com/example/App.kt", "run");

    assert!(
        r.edges
            .iter()
            .any(|e| e.dst == util && e.kind == EdgeKind::Imports),
        "`import com.example.Util` should resolve to com/example/Util.kt"
    );
    assert!(
        r.edges
            .iter()
            .any(|e| e.src == run && e.dst == send && e.kind == EdgeKind::Calls),
        "`u.send(n)` should reach Util.send across files"
    );
    assert!(
        r.edges
            .iter()
            .any(|e| e.src == send && e.dst == helper && e.kind == EdgeKind::Calls),
        "a method should reach a top-level function in its own file"
    );
}

/// #105 + #120 for Kotlin. `val u = Util()`, `val u: Util = …` and `fun f(u: Util)`
/// each pin `Util.send` rather than splitting with `Rival.send`; the bare `trim(n)`
/// inside `Util.send` is `this.trim()`, while the bare `helper(n)` beside it still
/// reaches the top-level function, because `Util` declares no `helper`.
#[test]
fn kotlin_typed_receivers_and_self_calls_pin_the_right_class() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/kotlin");
    let r = resolve::build(&root).unwrap();

    let app = "src/main/kotlin/com/example/App.kt";
    let util_file = "src/main/kotlin/com/example/Util.kt";
    let util_send = SymbolId::of(util_file, "Util.send");
    let rival_send = SymbolId::of(util_file, "Rival.send");
    let util_trim = SymbolId::of(util_file, "Util.trim");
    let rival_trim = SymbolId::of(util_file, "Rival.trim");
    let helper = SymbolId::of(util_file, "helper");

    let confs = |src: SymbolId, dst: SymbolId| -> Vec<f32> {
        r.edges
            .iter()
            .filter(|e| e.src == src && e.dst == dst && e.kind == EdgeKind::Calls)
            .map(|e| e.confidence)
            .collect()
    };
    for caller in ["run", "viaAscription", "viaParam"] {
        let src = SymbolId::of(app, caller);
        assert_eq!(confs(src, util_send), [0.85], "{caller} types its receiver");
        assert!(
            confs(src, rival_send).is_empty(),
            "{caller} must not reach Rival.send"
        );
    }
    assert_eq!(
        confs(util_send, util_trim),
        [0.9],
        "`trim(n)` is `this.trim()`"
    );
    assert!(
        confs(util_send, rival_trim).is_empty(),
        "and never Rival.trim"
    );
    assert_eq!(
        confs(util_send, helper),
        [0.95],
        "a bare call the class does not declare still reaches the top-level function"
    );
}

/// Scala, Tier 0–2: `import a.b.C` maps the dotted path to `a/b/C.scala`, and the
/// selector call `C.helper(n)` through that import reaches `C.helper` — a method
/// qualified by the object it lives in.
#[test]
fn scala_import_and_selector_call_resolve_across_files() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/scala");
    let r = resolve::build(&root).unwrap();

    let c = SymbolId::of("a/b/C.scala", "C");
    let helper = SymbolId::of("a/b/C.scala", "C.helper");
    let free = SymbolId::of("a/b/C.scala", "free");
    let run = SymbolId::of("x/Main.scala", "Main.run");

    assert_ne!(
        helper, free,
        "a method is qualified by its owner, a def is not"
    );
    assert!(
        r.edges
            .iter()
            .any(|e| e.dst == c && e.kind == EdgeKind::Imports),
        "`import a.b.C` should resolve to a/b/C.scala"
    );
    assert!(
        r.edges
            .iter()
            .any(|e| e.src == run && e.dst == helper && e.kind == EdgeKind::Calls),
        "`C.helper(n)` should reach C.helper across files"
    );
}

/// #105 + #120 for Scala. An ascribed `val b: Box` and a `def m(b: Box)` parameter
/// pin `Box.send`; the bare `trim(n)` inside `Box.send` is `this.trim()`.
#[test]
fn scala_typed_receivers_and_self_calls_pin_the_right_class() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/scala");
    let r = resolve::build(&root).unwrap();

    let box_send = SymbolId::of("a/b/C.scala", "Box.send");
    let rival_send = SymbolId::of("a/b/C.scala", "Rival.send");
    let box_trim = SymbolId::of("a/b/C.scala", "Box.trim");
    let rival_trim = SymbolId::of("a/b/C.scala", "Rival.trim");

    let confs = |src: SymbolId, dst: SymbolId| -> Vec<f32> {
        r.edges
            .iter()
            .filter(|e| e.src == src && e.dst == dst && e.kind == EdgeKind::Calls)
            .map(|e| e.confidence)
            .collect()
    };
    for caller in ["Main.viaParam", "Main.viaVal"] {
        let src = SymbolId::of("x/Main.scala", caller);
        assert_eq!(confs(src, box_send), [0.85], "{caller} types its receiver");
        assert!(
            confs(src, rival_send).is_empty(),
            "{caller} must not reach Rival.send"
        );
    }
    assert_eq!(
        confs(box_send, box_trim),
        [0.9],
        "`trim(n)` is `this.trim()`"
    );
    assert!(
        confs(box_send, rival_trim).is_empty(),
        "and never Rival.trim"
    );
}

/// C#, Tier 0–2. A `using` names a *namespace*, not a file, so the adapter
/// deliberately resolves no local path and mints an external namespace node
/// instead — that is the honest import target. Calls still cross files: the
/// type-qualified `Util.Helper(n)` binds by owner.
#[test]
fn csharp_using_is_external_and_a_qualified_call_still_crosses_files() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/csharp");
    let r = resolve::build(&root).unwrap();

    let helper = SymbolId::of("Util.cs", "Util.Helper");
    let send = SymbolId::of("Util.cs", "Util.Send");
    let run = SymbolId::of("App.cs", "App.Run");

    let ns_imports: Vec<&str> = r
        .edges
        .iter()
        .filter(|e| e.kind == EdgeKind::Imports)
        .filter_map(|e| r.nodes.iter().find(|n| n.id == e.dst))
        .filter(|n| n.kind == ir::NodeKind::External)
        .map(|n| n.name.as_str())
        .collect();
    assert!(
        ns_imports.contains(&"Demo") && ns_imports.contains(&"System.Text"),
        "a `using` imports an external namespace node: {ns_imports:?}"
    );

    assert!(
        r.edges
            .iter()
            .any(|e| e.src == run && e.dst == helper && e.kind == EdgeKind::Calls),
        "`Util.Helper(n)` should reach Util.Helper across files"
    );
    assert!(
        r.edges
            .iter()
            .any(|e| e.src == send && e.dst == helper && e.kind == EdgeKind::Calls),
        "a bare call inside the type should reach its sibling method"
    );
}

/// #105 + #120 for C#. A parameter, a field and `var x = new Util()` all write the
/// type down, so `u.Send(n)` pins `Util.Send` instead of splitting with
/// `Rival.Send`; the bare `Trim(n)` inside `Util.Send` is `this.Trim()`.
#[test]
fn csharp_typed_receivers_and_self_calls_pin_the_right_class() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/csharp");
    let r = resolve::build(&root).unwrap();

    let util_send = SymbolId::of("Util.cs", "Util.Send");
    let rival_send = SymbolId::of("Util.cs", "Rival.Send");
    let util_trim = SymbolId::of("Util.cs", "Util.Trim");
    let rival_trim = SymbolId::of("Util.cs", "Rival.Trim");

    let confs = |src: SymbolId, dst: SymbolId| -> Vec<f32> {
        r.edges
            .iter()
            .filter(|e| e.src == src && e.dst == dst && e.kind == EdgeKind::Calls)
            .map(|e| e.confidence)
            .collect()
    };
    for caller in ["App.ViaParam", "App.ViaField", "App.ViaVar"] {
        let src = SymbolId::of("App.cs", caller);
        assert_eq!(confs(src, util_send), [0.85], "{caller} types its receiver");
        assert!(
            confs(src, rival_send).is_empty(),
            "{caller} must not reach Rival.Send"
        );
    }
    assert_eq!(
        confs(util_send, util_trim),
        [0.9],
        "`Trim(n)` is `this.Trim()`"
    );
    assert!(
        confs(util_send, rival_trim).is_empty(),
        "and never Rival.Trim"
    );
}

/// C, Tier 0–2: a quoted `#include` resolves against the including file's own
/// directory and against an `include/` root above it, a system `<stdio.h>` mints
/// an external node, and a struct field is qualified by its struct.
///
/// Also the C linkage model (#116): `main.c` calls `util_helper()`, defined in
/// `util.c`, with nothing but an `#include` in between — an include binds a file,
/// not the names in it, so the edge comes from the project-wide file-scope lookup
/// the C adapter opts into via `bare_calls_resolve_globally`. `bump()` is `static`
/// in `util.c`, so the same call from `main.c` must resolve to nothing.
#[test]
fn c_includes_resolve_locally_and_to_an_include_root() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/c");
    let r = resolve::build(&root).unwrap();

    let main_mod = SymbolId::module("src/main.c");
    let util_h = SymbolId::module("src/util.h");
    let api_h = SymbolId::module("include/lib/api.h");
    let util_helper = SymbolId::of("src/util.c", "util_helper");
    let bump = SymbolId::of("src/util.c", "bump");
    let main = SymbolId::of("src/main.c", "main");

    let imports_from_main = |dst: SymbolId| {
        r.edges
            .iter()
            .any(|e| e.src == main_mod && e.dst == dst && e.kind == EdgeKind::Imports)
    };
    assert!(
        imports_from_main(util_h),
        "`#include \"util.h\"` should resolve beside the including file"
    );
    assert!(
        imports_from_main(api_h),
        "`#include \"lib/api.h\"` should resolve under an `include/` root above the file"
    );
    assert!(
        r.nodes
            .iter()
            .any(|n| n.id == SymbolId::of("src/util.h", "Point.x")),
        "a struct field is qualified by its struct"
    );
    assert!(
        r.edges
            .iter()
            .any(|e| e.src == util_helper && e.dst == bump && e.kind == EdgeKind::Calls),
        "a bare call should reach a file-local function"
    );

    let cross_file: Vec<f32> = r
        .edges
        .iter()
        .filter(|e| e.src == main && e.dst == util_helper && e.kind == EdgeKind::Calls)
        .map(|e| e.confidence)
        .collect();
    assert_eq!(
        cross_file,
        [0.8],
        "a bare cross-file call binds to the one non-static definition of the name"
    );
    assert!(
        !r.edges
            .iter()
            .any(|e| e.src == main && e.dst == bump && e.kind == EdgeKind::Calls),
        "a `static` definition in another file has internal linkage — never a target"
    );

    let external: Vec<&str> = r
        .nodes
        .iter()
        .filter(|n| n.kind == ir::NodeKind::External)
        .map(|n| n.name.as_str())
        .collect();
    assert!(
        external.contains(&"stdio.h"),
        "a system include mints an external node: {external:?}"
    );
}

/// C++, Tier 0–2: a quoted `#include` of a local header resolves, an out-of-line
/// `void Foo::bar()` is qualified `Foo.bar` off its `::` scope, and a member call
/// on a local `Foo` reaches that definition in the other file.
///
/// Plus the two halves of #116. A bare `free_helper(n)` reaches the definition in
/// `app.cc` through the flat linkage namespace, not through the `#include`. And
/// `f.bar()` lands on exactly one node: the header's `void bar();` prototype is a
/// declaration, so it is not captured as a method and cannot split the call 1/N
/// with the definition that implements it.
#[test]
fn cpp_include_and_member_call_resolve_across_files() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cpp");
    let r = resolve::build(&root).unwrap();

    let main_mod = SymbolId::module("src/main.cc");
    let header = SymbolId::module("src/app.hpp");
    let bar_def = SymbolId::of("src/app.cc", "Foo.bar");
    let free_helper = SymbolId::of("src/app.cc", "free_helper");
    let run = SymbolId::of("src/main.cc", "run");

    assert!(
        r.nodes.iter().any(|n| n.id == bar_def && n.name == "bar"),
        "`void Foo::bar()` is qualified by the owner in its `::` scope"
    );
    assert!(
        r.edges
            .iter()
            .any(|e| e.src == main_mod && e.dst == header && e.kind == EdgeKind::Imports),
        "`#include \"app.hpp\"` should resolve to the local header"
    );
    assert!(
        !r.nodes
            .iter()
            .any(|n| n.id == SymbolId::of("src/app.hpp", "Foo.bar")),
        "`void bar();` in the header is a declaration, not a second definition"
    );
    let to_bar: Vec<f32> = r
        .edges
        .iter()
        .filter(|e| e.src == run && e.dst == bar_def && e.kind == EdgeKind::Calls)
        .map(|e| e.confidence)
        .collect();
    assert_eq!(
        to_bar,
        [0.85],
        "`f.bar()` pins the one Foo::bar definition — `Foo f;` types the receiver (#105)"
    );
    assert!(
        r.edges
            .iter()
            .any(|e| e.src == bar_def && e.dst == free_helper && e.kind == EdgeKind::Calls),
        "a member should reach a free function in its own file"
    );

    let to_helper: Vec<f32> = r
        .edges
        .iter()
        .filter(|e| e.src == run && e.dst == free_helper && e.kind == EdgeKind::Calls)
        .map(|e| e.confidence)
        .collect();
    assert_eq!(
        to_helper,
        [0.8],
        "a bare `free_helper(n)` reaches the definition in the other file by linkage"
    );
}

/// #105 for C++: `Foo f; f.bar();` reaches `Foo::bar` and *only* that one, even
/// though `Other::bar` shares the name. Before the bindings query the receiver
/// had no type, so both were candidates at 1/N.
#[test]
fn cpp_typed_local_pins_the_owning_class_method() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cpp");
    let r = resolve::build(&root).unwrap();

    let run = SymbolId::of("src/main.cc", "run");
    let foo_bar = SymbolId::of("src/app.cc", "Foo.bar");
    let other_bar = SymbolId::of("src/app.hpp", "Other.bar");

    let targets = |dst: SymbolId| -> Vec<f32> {
        r.edges
            .iter()
            .filter(|e| e.src == run && e.dst == dst && e.kind == EdgeKind::Calls)
            .map(|e| e.confidence)
            .collect()
    };
    assert_eq!(targets(foo_bar), [0.85], "`Foo f; f.bar()` → Foo::bar");
    assert_eq!(
        targets(other_bar),
        [0.85],
        "`Other o; o.bar()` → Other::bar"
    );
    assert!(
        !r.edges
            .iter()
            .any(|e| e.src == run && e.dst == other_bar && e.site.start_line == 7),
        "the `f.bar()` line must not also reach the same-named method of another class"
    );
}

/// #120: a bare `close()` inside `~Foo()` means `this->close()` — `Foo::close`,
/// defined in the *other* file — not the inline `Other::close` that the bare-name
/// ladder finds first in this one. The destructor has no tags.scm capture, so the
/// enclosing definition is the class itself.
#[test]
fn cpp_bare_call_in_a_member_scopes_to_its_own_class() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cpp");
    let r = resolve::build(&root).unwrap();

    let foo = SymbolId::of("src/app.hpp", "Foo");
    let foo_close = SymbolId::of("src/app.cc", "Foo.close");
    let other_close = SymbolId::of("src/app.hpp", "Other.close");

    let confs: Vec<f32> = r
        .edges
        .iter()
        .filter(|e| e.src == foo && e.dst == foo_close && e.kind == EdgeKind::Calls)
        .map(|e| e.confidence)
        .collect();
    assert_eq!(confs, [0.9], "`close()` in ~Foo() binds Foo::close");
    assert!(
        !r.edges
            .iter()
            .any(|e| e.src == foo && e.dst == other_close && e.kind == EdgeKind::Calls),
        "and never the same-named method of an unrelated class (#120)"
    );
}

/// A Latin-1 test page used to abort the whole index with "stream did not contain
/// valid UTF-8", so no graph was written at all (#166). Such files are decoded
/// lossily and the rest of the repo still links.
#[test]
fn a_file_that_is_not_utf8_does_not_abort_the_index() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("a.py"), "def f():\n    return 1\n").unwrap();
    std::fs::write(
        root.join("b.py"),
        "from a import f\n\ndef g():\n    return f()\n",
    )
    .unwrap();
    std::fs::write(root.join("latin1.html"), b"<p>abc\xf1def</p>\n").unwrap();
    std::fs::write(
        root.join("legacy.py"),
        b"# caf\xe9\ndef h():\n    return 2\n",
    )
    .unwrap();

    let r = resolve::build(root).expect("index despite non-UTF-8 files");

    let name = |id: &SymbolId| {
        r.nodes
            .iter()
            .find(|n| &n.id == id)
            .map(|n| n.name.clone())
            .unwrap_or_default()
    };
    assert!(
        r.edges
            .iter()
            .any(|e| e.kind == EdgeKind::Calls && name(&e.src) == "g" && name(&e.dst) == "f"),
        "g -> f still links"
    );
    assert!(
        r.nodes.iter().any(|n| n.name == "h"),
        "the non-UTF-8 file itself is still parsed"
    );
}

/// A default import names no symbol, and the resolver bound one only when the file
/// exported exactly one name: `export type TimeoutOptions` beside `export default
/// function timeout` left calls through `import timeout from '../utils/timeout.js'`
/// with no edge at all (#174, sindresorhus/ky).
#[test]
fn default_imported_function_gets_import_and_call_edges() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("source/utils")).unwrap();
    std::fs::create_dir_all(root.join("source/core")).unwrap();
    let write = |path: &str, text: &str| std::fs::write(root.join(path), text).unwrap();
    write(
        "source/utils/timeout.ts",
        "export type TimeoutOptions = { timeout: number };\n\n\
         export default async function timeout(ms: number, options: TimeoutOptions) {\n  return ms;\n}\n",
    );
    write(
        "source/utils/later.ts",
        "export function helper() { return 0; }\n\
         export default function later(ms: number) {\n  return ms + helper();\n}\n",
    );
    write(
        "source/utils/named.ts",
        "export const unit = 1;\nfunction named(ms: number) {\n  return ms * unit;\n}\nexport default named;\n",
    );
    write(
        "source/core/Ky.ts",
        "import timeout from '../utils/timeout.js';\nimport later from '../utils/later';\n\
         import named from '../utils/named.js';\n\n\
         export class Ky {\n  async run() {\n    await timeout(1, { timeout: 2 });\n    return later(named(2));\n  }\n}\n",
    );

    let r = resolve::build(root).unwrap();
    let ky = SymbolId::module("source/core/Ky.ts");
    let run = SymbolId::of("source/core/Ky.ts", "Ky.run");
    for name in ["timeout", "later", "named"] {
        let target = SymbolId::of(&format!("source/utils/{name}.ts"), name);
        let has = |kind: EdgeKind, src: SymbolId| {
            r.edges
                .iter()
                .any(|e| e.kind == kind && e.src == src && e.dst == target)
        };
        assert!(has(EdgeKind::Imports, ky), "no Imports edge to {name}");
        assert!(
            has(EdgeKind::Calls, run),
            "no Calls edge from Ky.run to {name}"
        );
    }
}

/// `this.#retry()` is a call like `this.retry()`, but the member-call pattern only
/// matched a `property_identifier`, so a `#private` method had no callers and impact
/// on it reached nothing (#173, sindresorhus/ky).
#[test]
fn private_method_calls_link_to_the_method() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(
        root.join("ky.ts"),
        "export class Ky {\n  async #retry() { return 1; }\n  async run() { return this.#retry(); }\n\
         static again(ky: Ky) { return ky.#retry(); }\n}\n",
    )
    .unwrap();

    let r = resolve::build(root).unwrap();
    let retry = SymbolId::of("ky.ts", "Ky.#retry");
    for caller in ["Ky.run", "Ky.again"] {
        let src = SymbolId::of("ky.ts", caller);
        assert!(
            r.edges
                .iter()
                .any(|e| e.kind == EdgeKind::Calls && e.src == src && e.dst == retry),
            "no Calls edge from {caller} to Ky.#retry"
        );
    }
}

/// A call to a class runs its constructor, but only the class was credited, so
/// impact on the `__init__` / `constructor` a fix changed reached nothing (#175).
/// TypeScript's `new Ky()` was not a call at all.
#[test]
fn constructing_a_class_calls_its_constructor() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(
        root.join("ky.ts"),
        "export class Ky {\n  constructor(public x: number) {}\n}\n\
         export class Bare {}\n\
         export function make() { return new Ky(1); }\n\
         export function plain() { return new Bare(); }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("ser.py"),
        "class Deserializer:\n    def __init__(self, s):\n        self.s = s\n\n\
         def load(s):\n    return Deserializer(s)\n",
    )
    .unwrap();
    std::fs::write(
        root.join("use.py"),
        "from ser import Deserializer\n\ndef go():\n    return Deserializer(\"x\")\n",
    )
    .unwrap();

    let r = resolve::build(root).unwrap();
    let calls = |src: SymbolId, dst: SymbolId| {
        r.edges
            .iter()
            .any(|e| e.kind == EdgeKind::Calls && e.src == src && e.dst == dst)
    };
    let id = SymbolId::of;
    for (caller, class, ctor) in [
        (
            id("ky.ts", "make"),
            id("ky.ts", "Ky"),
            id("ky.ts", "Ky.constructor"),
        ),
        (
            id("ser.py", "load"),
            id("ser.py", "Deserializer"),
            id("ser.py", "Deserializer.__init__"),
        ),
        (
            id("use.py", "go"),
            id("ser.py", "Deserializer"),
            id("ser.py", "Deserializer.__init__"),
        ),
    ] {
        assert!(
            calls(caller, class),
            "construction is not a call to the class"
        );
        assert!(
            calls(caller, ctor),
            "construction does not reach the constructor"
        );
    }
    assert!(
        calls(id("ky.ts", "plain"), id("ky.ts", "Bare")),
        "a class without a constructor is still called"
    );
}

/// A function handed to someone else (`addCallback(self._onsuccess)`,
/// `registerTransitionHooks(applyLeave)`) had no edge, so impact on it reached
/// nothing (#176). Plain variables and field accesses passed the same way must not
/// gain edges.
#[test]
fn a_function_passed_as_a_value_is_referenced() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(
        root.join("files.py"),
        "class Store:\n    def _onsuccess(self, r):\n        return r\n\n\
         \x20   def data(self):\n        return 1\n\n\
         \x20   def stat(self, d, obj):\n        d.addCallback(self._onsuccess)\n        d.use(obj.data)\n        return d\n\n\
         def norm(x):\n    return x\n\n\
         LIMIT = 3\n\n\
         def go(xs):\n    return sorted(xs, key=norm, n=LIMIT)\n",
    )
    .unwrap();
    std::fs::write(
        root.join("hooks.ts"),
        "export function applyLeave() { return 1; }\nexport const LIMIT = 3;\n\
         export function register(a: unknown, b: unknown) { return [a, b]; }\n\
         export function ensure() { register(applyLeave, LIMIT); }\n\
         export const body = { value() { return 1; } };\n\
         export function size(xs: [string, number][]) {\n  for (const [key, value] of xs) { register(key, value); }\n}\n\
         export class T {\n  #done() { return 0; }\n  wire(el: { on(f: unknown): void }) { el.on(this.#done); }\n}\n",
    )
    .unwrap();

    let r = resolve::build(root).unwrap();
    let refs = |src: SymbolId| -> Vec<SymbolId> {
        let mut v: Vec<SymbolId> = r
            .edges
            .iter()
            .filter(|e| e.kind == EdgeKind::References && e.src == src)
            .map(|e| e.dst)
            .collect();
        v.sort_by_key(|id| id.0);
        v
    };
    let id = SymbolId::of;
    assert_eq!(
        refs(id("files.py", "Store.stat")),
        vec![id("files.py", "Store._onsuccess")],
        "self._onsuccess is referenced; obj.data is not guessed by name"
    );
    assert_eq!(refs(id("files.py", "go")), vec![id("files.py", "norm")]);
    assert_eq!(
        refs(id("hooks.ts", "ensure")),
        vec![id("hooks.ts", "applyLeave")]
    );
    assert_eq!(
        refs(id("hooks.ts", "T.wire")),
        vec![id("hooks.ts", "T.#done")]
    );
    assert_eq!(
        refs(id("hooks.ts", "size")),
        vec![],
        "a loop variable is not the object-literal method that shares its name"
    );
    assert!(
        !r.edges.iter().any(|e| e.kind == EdgeKind::Calls
            && e.src == id("files.py", "Store.stat")
            && e.dst == id("files.py", "Store._onsuccess")),
        "a function passed along is not called here"
    );
}

/// A name the importing file defines itself is not reported missing. Rust's
/// `use super::real` inside an inline `mod tests` names the file around it; the
/// adapter maps `super` to the enclosing crate's root, and a file outside that
/// crate's `src` then looked like an import of a name the crate lacks.
#[test]
fn an_import_of_a_name_the_file_defines_is_not_dangling() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("Cargo.toml"),
        "[package]\nname = \"demo\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(tmp.path().join("src")).unwrap();
    std::fs::write(
        tmp.path().join("src/lib.rs"),
        "pub fn other() -> u32 { 1 }\n",
    )
    .unwrap();
    let fixtures = tmp.path().join("tests/fixtures");
    std::fs::create_dir_all(&fixtures).unwrap();
    std::fs::write(
        fixtures.join("lib.rs"),
        "pub fn real(x: u32) -> u32 { x + 1 }\n\
         #[cfg(test)]\n\
         mod tests {\n\
             use super::real;\n\
             use crate::gone;\n\
             #[test]\n\
             fn t() { assert_eq!(real(1), gone()); }\n\
         }\n",
    )
    .unwrap();

    let r = resolve::build(tmp.path()).unwrap();
    let names: Vec<&str> = r.dangling.iter().map(|d| d.name.as_str()).collect();
    assert!(
        !names.contains(&"real"),
        "defined in the file itself: {names:?}"
    );
    assert!(
        names.contains(&"gone"),
        "a name defined nowhere is still reported: {names:?}"
    );
}

/// An import of a name its in-repo target does not define, and the calls through
/// it, are kept as records (#195). They used to vanish: there is no node to point
/// an edge at, so resolution dropped them and nothing reported the break.
#[test]
fn an_import_of_a_missing_name_is_recorded_as_dangling() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        src.join("util.ts"),
        "export function present() { return 1; }\n\
         export function other() { return 2; }\n\
         function hidden() { return 3; }\n",
    )
    .unwrap();
    std::fs::write(
        src.join("app.ts"),
        "import { present, gone, hidden } from \"./util\";\n\
         import * as u from \"./util\";\n\
         export function main() {\n\
           present();\n\
           gone();\n\
           u.missing();\n\
           u.other();\n\
           return hidden();\n\
         }\n",
    )
    .unwrap();

    let r = resolve::build(tmp.path()).unwrap();
    let found: Vec<(ir::DanglingKind, &str, &str, &str)> = r
        .dangling
        .iter()
        .map(|d| {
            (
                d.kind,
                d.name.as_str(),
                d.module_path.as_str(),
                d.target_module.as_str(),
            )
        })
        .collect();
    use ir::DanglingKind::{Call, Import};
    assert!(
        found.contains(&(Import, "gone", "src/app.ts", "src/util.ts")),
        "the import itself: {found:?}"
    );
    assert!(
        found.contains(&(Call, "gone", "src/app.ts", "src/util.ts")),
        "the call through it: {found:?}"
    );
    assert!(
        found.contains(&(Call, "missing", "src/app.ts", "src/util.ts")),
        "a member the namespace import's file lacks: {found:?}"
    );
    for fine in ["present", "other", "hidden"] {
        assert!(
            !found.iter().any(|(_, name, _, _)| *name == fine),
            "{fine} is defined in util.ts, so it is not dangling: {found:?}"
        );
    }
    let call = r
        .dangling
        .iter()
        .find(|d| d.kind == Call && d.name == "gone")
        .unwrap();
    let main = r.nodes.iter().find(|n| n.name == "main").unwrap();
    assert_eq!(
        call.src, main.id,
        "the call is held by the function it is in"
    );
}
