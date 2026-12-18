//! GraphStore contract: any backend must round-trip the graph and the extract
//! cache identically. Written against `&mut dyn GraphStore` so a future
//! `SamyamaStore` runs the same suite by adding one `#[test]` wrapper.

use ir::{Edge, EdgeKind, Node, NodeKind, Span, SymbolId};
use parse::{CachedFile, FileExtract};
use std::path::PathBuf;
use store::{Dir, GraphStore, RedbStore, Unresolved};

fn span() -> Span {
    Span {
        start_line: 1,
        start_col: 1,
        end_line: 1,
        end_col: 1,
    }
}

fn node(module: &str, name: &str, kind: NodeKind) -> Node {
    Node {
        id: SymbolId::of(module, name),
        kind,
        name: name.to_owned(),
        qualified_name: name.to_owned(),
        module_path: module.to_owned(),
        span: span(),
        extra_spans: Vec::new(),
        is_exported: true,
        is_default_export: false,
        is_test: false,
        risk: ir::RiskScores::default(),
        doc: None,
        route_path: None,
    }
}

fn tmp(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "ripple-contract-{}-{}.redb",
        tag,
        std::process::id()
    ))
}

/// The reusable contract every GraphStore impl must satisfy.
fn run_contract(store: &mut dyn GraphStore) {
    let caller = node("a.ts", "run", NodeKind::Function);
    let callee = node("b.ts", "helper", NodeKind::Function);
    let edge = Edge {
        src: caller.id,
        dst: callee.id,
        kind: EdgeKind::Calls,
        confidence: 0.95,
        site: span(),
        source: ir::EdgeSource::Extracted,
    };

    store
        .write(&[caller.clone(), callee.clone()], &[edge])
        .unwrap();
    let graph = store.load().unwrap();

    // nodes round-trip
    assert_eq!(graph.node_count(), 2);
    assert_eq!(graph.get(caller.id).unwrap().name, "run");

    // edge survives and is traversable in both directions
    let out = graph.neighbors(caller.id, Dir::Out, Some(&[EdgeKind::Calls]), 1);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].node.id, callee.id);
    let inc = graph.neighbors(callee.id, Dir::In, Some(&[EdgeKind::Calls]), 1);
    assert_eq!(inc.len(), 1);
    assert_eq!(inc[0].node.id, caller.id);

    // extract cache round-trips
    let cf = CachedFile {
        canonical: PathBuf::from("/proj/a.ts"),
        module_path: "a.ts".to_owned(),
        hash: "deadbeef".to_owned(),
        extract: FileExtract::default(),
    };
    store.write_extracts(&[cf]).unwrap();
    let cache = store.read_extracts().unwrap();
    assert_eq!(cache.len(), 1);
    assert_eq!(cache["a.ts"].hash, "deadbeef");

    // roots round-trip, and are empty before anything records them
    assert!(store.read_roots().unwrap().is_empty());
    let roots = vec![
        ("web".to_owned(), PathBuf::from("/proj/web")),
        ("api".to_owned(), PathBuf::from("/proj/api")),
    ];
    store.write_roots(&roots).unwrap();
    assert_eq!(store.read_roots().unwrap(), roots);

    // writing the graph again must not wipe the extract cache or the roots
    store.write(std::slice::from_ref(&caller), &[]).unwrap();
    assert_eq!(store.read_extracts().unwrap().len(), 1);
    assert_eq!(store.read_roots().unwrap(), roots);

    // write_index replaces all three at once — what `ripple index` uses, so that a
    // crash can't leave a graph, a cache and a root list describing different runs
    let cf2 = CachedFile {
        canonical: PathBuf::from("/proj/b.ts"),
        module_path: "b.ts".to_owned(),
        hash: "cafe".to_owned(),
        extract: FileExtract::default(),
    };
    let roots2 = vec![("solo".to_owned(), PathBuf::from("/proj"))];
    store
        .write_index(
            &[caller, callee],
            &[],
            Unresolved::default(),
            &[cf2],
            &roots2,
        )
        .unwrap();
    let graph = store.load().unwrap();
    assert_eq!(graph.node_count(), 2);
    let cache = store.read_extracts().unwrap();
    assert_eq!(cache.len(), 1, "the old cache row is replaced, not merged");
    assert_eq!(cache["b.ts"].hash, "cafe");
    assert_eq!(store.read_roots().unwrap(), roots2);
}

/// Edges are stored as JSON, so a graph written before `source` existed must still
/// load — as `Extracted`, since that's what produced every pre-provenance edge.
#[test]
fn an_edge_without_provenance_loads_as_extracted() {
    let old = r#"{"src":1,"dst":2,"kind":"Calls","confidence":0.95,
                  "site":{"start_line":1,"start_col":1,"end_line":1,"end_col":1}}"#;
    let e: Edge = serde_json::from_str(old).expect("pre-provenance edge must deserialize");
    assert_eq!(e.source, ir::EdgeSource::Extracted);
}

/// Exact-only lookup made every Elixir module unfindable by the name a human types:
/// a module's name *is* its qualified name, so `impact LfgPost` matched nothing while
/// `impact FiveNoobs.Lfgs.LfgPost` worked. The rule widens only when the stricter one
/// finds nothing, and reports which one fired.
#[test]
fn a_name_lookup_widens_only_when_it_has_to() {
    use store::{InMemoryGraph, Match};

    let mut module = node(
        "lfgs/lfg_post.ex",
        "FiveNoobs.Lfgs.LfgPost",
        NodeKind::Class,
    );
    module.qualified_name = "FiveNoobs.Lfgs.LfgPost".to_owned();
    let mut other = node(
        "lfgs/lfg_posts.ex",
        "FiveNoobs.Lfgs.LfgPosts",
        NodeKind::Class,
    );
    other.qualified_name = "FiveNoobs.Lfgs.LfgPosts".to_owned();
    let get_post = node("lfgs/lfg_posts.ex", "get_post", NodeKind::Function);
    let graph = InMemoryGraph::from_parts(vec![module, other, get_post], Vec::new());

    let (hit, how) = graph.lookup("get_post").expect("exact");
    assert_eq!((hit.len(), how), (1, Match::Exact));

    // the name a human types is the last segment
    let (hit, how) = graph.lookup("LfgPost").expect("suffix");
    assert_eq!(how, Match::QualifiedSuffix);
    assert_eq!(
        hit.iter().map(|n| n.name.as_str()).collect::<Vec<_>>(),
        vec!["FiveNoobs.Lfgs.LfgPost"],
        "a suffix must land on a segment boundary, so LfgPosts is not a match"
    );

    // exact wins over the looser rules even when both could match
    let (hit, how) = graph.lookup("FiveNoobs.Lfgs.LfgPost").expect("exact");
    assert_eq!((hit.len(), how), (1, Match::Exact));

    // last resort, case-insensitive, and it says so
    let (hit, how) = graph.lookup("lfgpost").expect("substring");
    assert_eq!(how, Match::Substring);
    assert_eq!(hit.len(), 2, "both LfgPost and LfgPosts contain it");

    assert!(graph.lookup("nothing_like_this").is_none());
    assert!(
        graph.lookup("lfg_post").is_none(),
        "matching ignores case, not punctuation — a module path is not a symbol name"
    );
}

#[test]
fn redb_store_satisfies_contract() {
    let path = tmp("redb");
    let _ = std::fs::remove_file(&path);
    let mut s = RedbStore::open(&path);
    run_contract(&mut s);
    let _ = std::fs::remove_file(&path);
}

/// A missing index and a locked one are different problems, and the message has
/// to say which. Before #38's follow-up, a query issued while an index was
/// running reported "run `ripple index` first" — advice for the wrong problem,
/// given an index was exactly what was running.
#[test]
fn a_missing_index_says_so_and_a_lock_is_not_confused_with_it() {
    let path = tmp("absent").join("graph.redb");
    let _ = std::fs::remove_dir_all(path.parent().unwrap());

    let err = match RedbStore::open(&path).load() {
        Err(e) => e.to_string(),
        Ok(_) => panic!("loading an absent index must fail"),
    };
    assert!(err.contains("run `ripple index` first"), "{err}");
    assert!(
        !err.contains("Cannot acquire lock"),
        "an absent database is not a contended one: {err}"
    );

    // the read paths treat "no database" as "nothing cached", not as an error
    let s = RedbStore::open(&path);
    assert!(s.read_extracts().unwrap().is_empty());
    assert!(s.read_roots().unwrap().is_empty());
    assert!(s.read_file_stamps().unwrap().is_empty());
}

fn spanned(mut n: Node, start: u32, end: u32) -> Node {
    n.span.start_line = start;
    n.span.end_line = end;
    n.span.end_col = 80;
    n
}

/// An Elixir function is stored by its bare name inside its module, so the name a
/// human types, `Event.changeset`, matched nothing (#148).
#[test]
fn owner_dot_member_finds_a_member_inside_its_owner() {
    use store::{InMemoryGraph, Match};

    let mut event = spanned(
        node("events/event.ex", "FiveNoobs.Events.Event", NodeKind::Class),
        1,
        20,
    );
    event.qualified_name = "FiveNoobs.Events.Event".to_owned();
    let changeset = spanned(
        node("events/event.ex", "changeset", NodeKind::Function),
        5,
        9,
    );
    let elsewhere = spanned(node("other.ex", "changeset", NodeKind::Function), 2, 4);
    let graph = InMemoryGraph::from_parts(vec![event, changeset, elsewhere], Vec::new());

    for query in ["Event.changeset", "FiveNoobs.Events.Event.changeset"] {
        let (hit, how) = graph.lookup(query).expect(query);
        assert_eq!(how, Match::QualifiedSuffix, "{query}");
        assert_eq!(
            hit.iter()
                .map(|n| n.module_path.as_str())
                .collect::<Vec<_>>(),
            vec!["events/event.ex"],
            "{query}: only the changeset inside Event"
        );
    }
}

/// A Rust method lives in an `impl` block, outside its struct's span, and is
/// qualified `Arms::load`. The dotted form agents type for every language found
/// nothing, though the docs say either works; and a field sharing a method's name
/// hid the method (#169).
#[test]
fn dotted_and_path_forms_find_the_same_rust_members() {
    use store::{InMemoryGraph, Match};

    let arms = spanned(node("stats.rs", "Arms", NodeKind::Class), 1, 4);
    let mut load = spanned(node("stats.rs", "load", NodeKind::Method), 10, 20);
    load.qualified_name = "Arms::load".to_owned();
    load.id = SymbolId::of("stats.rs", "Arms::load");
    let mut other = spanned(node("stats.rs", "load", NodeKind::Method), 30, 35);
    other.qualified_name = "Cache::load".to_owned();
    other.id = SymbolId::of("stats.rs", "Cache::load");
    let graph = InMemoryGraph::from_parts(vec![arms, load.clone(), other], Vec::new());

    for query in ["Arms.load", "Arms::load"] {
        let (hit, how) = graph.lookup(query).expect(query);
        assert_eq!(how, Match::Exact, "{query}");
        assert_eq!(
            hit.iter().map(|n| n.id).collect::<Vec<_>>(),
            vec![load.id],
            "{query}: only the load on Arms"
        );
    }

    let mut field = spanned(node("graph.rs", "edges", NodeKind::Field), 2, 2);
    field.qualified_name = "Graph.edges".to_owned();
    field.id = SymbolId::of("graph.rs", "Graph.edges");
    let mut getter = spanned(node("graph.rs", "edges", NodeKind::Method), 8, 10);
    getter.qualified_name = "Graph::edges".to_owned();
    getter.id = SymbolId::of("graph.rs", "Graph::edges");
    let mut variant_field = spanned(node("kind.rs", "path", NodeKind::Field), 3, 3);
    variant_field.qualified_name = "Kind::Route.path".to_owned();
    variant_field.id = SymbolId::of("kind.rs", "Kind::Route.path");
    let graph = InMemoryGraph::from_parts(
        vec![field.clone(), getter.clone(), variant_field.clone()],
        Vec::new(),
    );
    for query in ["Graph.edges", "Graph::edges"] {
        let (hit, how) = graph.lookup(query).expect(query);
        assert_eq!(how, Match::Exact, "{query}");
        assert_eq!(
            hit.iter().map(|n| n.id).collect::<Vec<_>>(),
            vec![field.id, getter.id],
            "{query}: the field and the method"
        );
    }
    let (hit, how) = graph.lookup("Route.path").expect("variant field");
    assert_eq!(how, Match::QualifiedSuffix);
    assert_eq!(hit[0].id, variant_field.id);
}

/// Unresolved records ride with the graph they were resolved from: `load` hands
/// them back, and the next index replaces them rather than adding to them
/// (#195, #197).
#[test]
fn dangling_records_round_trip_and_are_replaced_by_the_next_index() {
    let path = tmp("dangling");
    let _ = std::fs::remove_file(&path);
    let mut store = RedbStore::open(&path);
    let holder = node("a.ts", "main", NodeKind::Function);
    let record = ir::Dangling {
        src: holder.id,
        module_path: "a.ts".to_owned(),
        name: "gone".to_owned(),
        target_module: "util.ts".to_owned(),
        kind: ir::DanglingKind::Import,
        site: span(),
        confidence: 0.9,
    };
    let unserved = ir::Unserved {
        src: holder.id,
        module_path: "a.ts".to_owned(),
        key: ir::RouteKey {
            transport: ir::Transport::Http,
            method: Some("GET".to_owned()),
            path: vec![ir::Segment::Literal("users".to_owned()), ir::Segment::Param],
        },
        line: 3,
    };
    store
        .write_index(
            std::slice::from_ref(&holder),
            &[],
            Unresolved {
                dangling: &[record],
                unserved: &[unserved],
            },
            &[],
            &[],
        )
        .unwrap();
    let loaded = store.load().unwrap();
    assert_eq!(loaded.dangling().len(), 1);
    assert_eq!(loaded.dangling()[0].name, "gone");
    assert_eq!(loaded.dangling()[0].src, holder.id);
    assert_eq!(loaded.unserved().len(), 1);
    assert_eq!(
        loaded.unserved()[0].key.to_string(),
        "Http GET /users/:param"
    );

    store
        .write_index(
            std::slice::from_ref(&holder),
            &[],
            Unresolved::default(),
            &[],
            &[],
        )
        .unwrap();
    assert!(
        store.load().unwrap().dangling().is_empty(),
        "a fixed import must not linger from the previous index"
    );
    assert!(store.load().unwrap().unserved().is_empty());
    assert!(
        store.load().unwrap().unresolved_recorded(),
        "an empty list from a current index is a real none"
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn an_index_without_record_tables_says_it_never_looked() {
    let path = tmp("unrecorded");
    let _ = std::fs::remove_file(&path);
    let mut store = RedbStore::open(&path);
    let holder = node("a.ts", "main", NodeKind::Function);
    // what an index written before #195 holds: nodes and edges, no record tables
    store.write(std::slice::from_ref(&holder), &[]).unwrap();
    let loaded = store.load().unwrap();
    assert!(loaded.dangling().is_empty());
    assert!(!loaded.unresolved_recorded());
    let _ = std::fs::remove_file(&path);
}
