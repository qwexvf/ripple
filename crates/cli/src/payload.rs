//! Machine-readable answers, shared by `--json`, the MCP tools and the daemon
//! socket: one builder per query, so the three surfaces cannot drift (#188).
//!
//! They had drifted. MCP, the surface an agent reads, lost the lookup rule, the
//! line numbers and the truncation counts the CLI had gained, and the daemon
//! defaulted `neighbors` to the opposite direction. A field added here now
//! reaches every surface at once, and every row naming a symbol names it with
//! [`symbol_fields`].

use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap};
use store::{Dir, InMemoryGraph};

/// The fields every row that names a symbol carries: which one (`symbol`,
/// `qualified`, `kind`), and where (`module`, `line`).
pub(crate) fn symbol_fields(n: &ir::Node) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("symbol".into(), json!(n.name));
    m.insert("qualified".into(), json!(n.qualified_name));
    m.insert("kind".into(), json!(format!("{:?}", n.kind)));
    m.insert("module".into(), json!(n.module_path));
    m.insert("line".into(), json!(n.span.start_line));
    m
}

/// [`symbol_fields`] plus the row's own fields; a key in `extra` wins.
pub(crate) fn row(n: &ir::Node, extra: Value) -> Value {
    let mut m = symbol_fields(n);
    if let Value::Object(e) = extra {
        m.extend(e);
    }
    Value::Object(m)
}

/// `--in-file` / `in_file`: narrow matches to symbols whose path contains `want`.
/// One name is routinely several symbols (`get` is seven resolvers). No match is
/// an error, because an empty answer reads as "nothing depends on it".
pub(crate) fn narrow<'g>(
    matches: Vec<&'g ir::Node>,
    query: &str,
    want: Option<&str>,
) -> Result<Vec<&'g ir::Node>, String> {
    let Some(want) = want else {
        return Ok(matches);
    };
    let narrowed: Vec<&ir::Node> = matches
        .into_iter()
        .filter(|n| n.module_path.contains(want))
        .collect();
    if narrowed.is_empty() {
        return Err(format!("no symbol '{query}' in a file matching '{want}'"));
    }
    Ok(narrowed)
}

/// Resolve a query to symbols, the same way on every surface, and describe how.
pub(crate) fn lookup<'g>(
    graph: &'g InMemoryGraph,
    query: &str,
    in_file: Option<&str>,
) -> Result<(Vec<&'g ir::Node>, store::Match), String> {
    let Some((nodes, how)) = graph.lookup(query) else {
        return Err(format!("no symbol matched: {query}"));
    };
    Ok((narrow(nodes, query, in_file)?, how))
}

/// The machine-readable form of a lookup: which rule matched the query, how many
/// symbols it matched, and the first few of them. `ambiguous` is true whenever
/// the answer is about anything other than one exactly-named symbol.
pub(crate) fn lookup_json(query: &str, nodes: &[&ir::Node], how: store::Match) -> Value {
    const SHOWN: usize = 10;
    let rule = match how {
        store::Match::Exact => "exact",
        store::Match::QualifiedSuffix => "qualified_suffix",
        store::Match::Substring => "substring",
    };
    json!({
        "query": query,
        "match": rule,
        "candidates": nodes.len(),
        "ambiguous": how != store::Match::Exact || nodes.len() > 1,
        "matched": nodes.iter().take(SHOWN).map(|n| Value::Object(symbol_fields(n))).collect::<Vec<_>>(),
    })
}

/// A blast radius. `site_line` is where the hit uses the symbol it was reached
/// from: the line to open, which the definition line is not.
pub(crate) fn impact(graph: &InMemoryGraph, imp: &query::Impact, lookups: Vec<Value>) -> Value {
    let hits: Vec<Value> = imp
        .hits
        .iter()
        .map(|h| {
            let parent = graph.get(h.from);
            let site = graph
                .out_edges(h.node.id)
                .iter()
                .find(|e| e.dst == h.from && e.kind == h.via && e.site.start_line > 0)
                .map(|e| e.site.start_line);
            row(
                &h.node,
                json!({
                    "score": h.score, "weight": h.weight, "confidence": h.confidence,
                    "depth": h.depth, "via": format!("{:?}", h.via),
                    "risk": h.node.risk.composite, "site_line": site,
                    // `from` makes the result a graph rather than a list: depth and
                    // via say how far and along what kind of edge, never from where
                    "from": parent.map(|n| n.name.clone()),
                    "from_module": parent.map(|n| n.module_path.clone()),
                }),
            )
        })
        .collect();
    json!({
        "lookups": lookups,
        "shown": hits.len(),
        "total": imp.reached,
        "reached": imp.reached,
        "hits": hits,
        "tests_to_run": tests_to_run(&imp.tests),
    })
}

/// How many tests a `tests_to_run` list shows before it reports a cut.
const TESTS_SHOWN: usize = 20;

/// A test that reaches a change, and how far away it is.
pub(crate) fn test_row(t: &query::TestHit) -> Value {
    row(&t.node, json!({ "depth": t.depth }))
}

/// The tests to run after a change, nearest first, with the cut reported (#192).
pub(crate) fn tests_to_run(tests: &[query::TestHit]) -> Value {
    let shown: Vec<Value> = tests.iter().take(TESTS_SHOWN).map(test_row).collect();
    json!({ "shown": shown.len(), "total": tests.len(), "tests": shown })
}

/// One hop (or `depth` hops) of callers or callees for every matched symbol.
/// Inbound, a type's answer includes the callers of its members (#144). `limit`
/// cuts the rows, and the cut is reported.
pub(crate) fn neighbors(
    graph: &InMemoryGraph,
    matches: &[&ir::Node],
    lookup: Value,
    dir: Dir,
    depth: usize,
    limit: Option<usize>,
) -> Value {
    let mut rows = Vec::new();
    for start in matches {
        for h in graph.neighbors(start.id, dir, Some(&crate::NEIGHBOR_KINDS), depth) {
            rows.push(row(
                &h.node,
                json!({
                    "edge": format!("{:?}", h.edge.kind), "confidence": h.edge.confidence,
                    "source": format!("{:?}", h.edge.source),
                    // a caller is shown at its call site, a callee at its definition
                    "line": crate::row_line(&h, dir), "depth": h.depth,
                    // which node this hop hangs off: without it a depth-3 walk is a
                    // flat list and the chain cannot be reconstructed
                    "from": crate::parent_of(&h, dir).and_then(|p| graph.get(p)).map(|n| n.name.clone()),
                    // which matched symbol this row answers about, when the name was ambiguous
                    "target": start.name, "target_module": start.module_path,
                }),
            ));
        }
        if dir == Dir::In {
            for (h, member) in crate::member_callers(graph, start) {
                rows.push(row(
                    &h.node,
                    json!({
                        "edge": format!("{:?}", h.edge.kind), "confidence": h.edge.confidence,
                        "source": format!("{:?}", h.edge.source),
                        "line": crate::row_line(&h, Dir::In), "depth": 1,
                        "from": member.name, "via_member": member.name,
                        "target": start.name, "target_module": start.module_path,
                    }),
                ));
            }
        }
    }
    let total = rows.len();
    if let Some(limit) = limit {
        rows.truncate(limit);
    }
    json!({
        "direction": if dir == Dir::In { "in" } else { "out" },
        "lookup": lookup,
        "shown": rows.len(),
        "total": total,
        "neighbors": rows,
    })
}

/// The symbols a `risk` query names: a symbol lookup, or every symbol in a file
/// whose path is the query. The lookup says which it was.
pub(crate) fn risk_targets<'g>(
    graph: &'g InMemoryGraph,
    query: &str,
) -> Result<(Vec<&'g ir::Node>, Value), String> {
    if let Some((nodes, how)) = graph.lookup(query) {
        let described = lookup_json(query, &nodes, how);
        return Ok((nodes, described));
    }
    let nodes = graph.nodes_in_file(query);
    if nodes.is_empty() {
        return Err(format!("no symbol or file matching: {query}"));
    }
    let described = json!({
        "query": query, "match": "file", "candidates": nodes.len(), "ambiguous": false,
    });
    Ok((nodes, described))
}

/// Risk terms per symbol. Without history the git terms are `null`, not `0.0`,
/// which would read as "least risky" (#124); `git_signals_unknown` says why.
pub(crate) fn risk(
    nodes: &[&ir::Node],
    lookup: Value,
    caveat: Option<&str>,
    limit: Option<usize>,
) -> Value {
    let git = |v: f32| caveat.is_none().then_some(v);
    let rows: Vec<Value> = nodes
        .iter()
        .take(limit.unwrap_or(usize::MAX))
        .map(|n| {
            let r = &n.risk;
            row(
                n,
                json!({
                    "composite": r.composite, "churn": git(r.churn),
                    "bug_density": git(r.bug_density), "ownership": git(r.ownership),
                    "fanout": r.fanout, "test_proximity": r.test_proximity,
                }),
            )
        })
        .collect();
    json!({
        "lookup": lookup,
        "git_signals_unknown": caveat,
        "shown": rows.len(),
        "total": nodes.len(),
        "risk": rows,
    })
}

/// A route from one matched symbol to another.
pub(crate) type Routed<'g> = (&'g ir::Node, &'g ir::Node, query::Route);

/// Every route between every start and every target, shortest first and most
/// confident among equals, cut to `limit`; with the count before the cut.
pub(crate) fn routes<'g>(
    graph: &InMemoryGraph,
    starts: &[&'g ir::Node],
    targets: &[&'g ir::Node],
    depth: usize,
    limit: usize,
) -> (Vec<Routed<'g>>, usize) {
    let mut out: Vec<Routed<'g>> = Vec::new();
    for s in starts {
        for t in targets {
            if s.id == t.id {
                continue;
            }
            for r in query::paths(graph, s.id, t.id, depth, limit) {
                out.push((s, t, r));
            }
        }
    }
    out.sort_by(|a, b| {
        a.2.steps
            .len()
            .cmp(&b.2.steps.len())
            .then(b.2.confidence.total_cmp(&a.2.confidence))
            .then(a.0.id.0.cmp(&b.0.id.0))
            .then(a.1.id.0.cmp(&b.1.id.0))
    });
    let total = out.len();
    out.truncate(limit);
    (out, total)
}

/// Routes between two symbols, each step with its edge and the symbol it lands on.
pub(crate) fn paths(routes: &[Routed<'_>], total: usize, lookups: Vec<Value>) -> Value {
    let out: Vec<Value> = routes
        .iter()
        .map(|(from, to, r)| {
            json!({
                "from": Value::Object(symbol_fields(from)),
                "to": Value::Object(symbol_fields(to)),
                "hops": r.steps.len(),
                "confidence": r.confidence,
                "steps": r.steps.iter().map(|s| row(&s.node, json!({
                    "edge": format!("{:?}", s.edge.kind),
                    "edge_confidence": s.edge.confidence,
                    "source": format!("{:?}", s.edge.source),
                    "site_line": s.edge.site.start_line,
                }))).collect::<Vec<_>>(),
            })
        })
        .collect();
    json!({ "lookups": lookups, "shown": out.len(), "total": total, "routes": out })
}

/// Every edge between any symbol `from` names and any symbol `to` names.
pub(crate) fn explain(
    graph: &InMemoryGraph,
    froms: &[&ir::Node],
    tos: &[&ir::Node],
    lookups: Vec<Value>,
) -> Value {
    let to_ids: std::collections::HashSet<ir::SymbolId> = tos.iter().map(|n| n.id).collect();
    let mut out = Vec::new();
    for f in froms {
        for e in graph.out_edges(f.id).iter().chain(graph.in_edges(f.id)) {
            let other = if e.src == f.id { e.dst } else { e.src };
            if !to_ids.contains(&other) {
                continue;
            }
            let Some(o) = graph.get(other) else {
                continue;
            };
            out.push(json!({
                "kind": format!("{:?}", e.kind), "confidence": e.confidence,
                "source": format!("{:?}", e.source),
                "direction": if e.src == f.id { "from→to" } else { "to→from" },
                "site_line": e.site.start_line,
                "from": Value::Object(symbol_fields(f)),
                "to": Value::Object(symbol_fields(o)),
            }));
        }
    }
    json!({ "lookups": lookups, "edges": out })
}

/// Symbols by name, best match first, cut to `limit`.
pub(crate) fn search(hits: &[(u32, &ir::Node)], limit: usize) -> Value {
    let out: Vec<Value> = hits
        .iter()
        .take(limit)
        .map(|(score, n)| row(n, json!({ "score": score })))
        .collect();
    json!({ "shown": out.len(), "total": hits.len(), "results": out })
}

/// Every module path a document names, under any of the keys rows use for one.
///
/// Read off the finished document rather than threaded through each builder, so
/// a new answer cannot forget to report the files it rests on.
pub(crate) fn modules_in(doc: &Value) -> BTreeSet<String> {
    const KEYS: [&str; 3] = ["module", "from_module", "target_module"];
    let mut out = BTreeSet::new();
    let mut stack = vec![doc];
    while let Some(v) = stack.pop() {
        match v {
            Value::Object(m) => {
                for (k, v) in m {
                    match v.as_str() {
                        Some(path) if KEYS.contains(&k.as_str()) => {
                            out.insert(path.to_owned());
                        }
                        _ => stack.push(v),
                    }
                }
            }
            Value::Array(items) => stack.extend(items),
            _ => {}
        }
    }
    out
}

/// Attach `stale`: the files this answer rests on that changed since indexing.
/// Always present, so an empty list means "checked, current" (#189).
pub(crate) fn with_stale(mut doc: Value, stale: Vec<String>) -> Value {
    if let Value::Object(m) = &mut doc {
        m.insert("stale".into(), json!(stale));
    }
    doc
}

/// How many missing co-changes an answer shows before it reports a cut.
const MISSING_SHOWN: usize = 10;

/// `(together, of)` for a missing co-change: how many of the partner's commits
/// also touched the absent file. The pair's score is shared commits over the
/// smaller file's count, so the shared count is recoverable from it. `None`
/// when either file's count is unknown.
pub(crate) fn cochange_counts(
    m: &query::MissingCoChange,
    commits: &HashMap<String, u32>,
) -> Option<(u32, u32)> {
    let partner = *commits.get(&m.partner)?;
    let absent = *commits.get(&m.node.module_path)?;
    let together = (m.score * partner.min(absent) as f32).round() as u32;
    Some((together, partner))
}

/// Share of the changed file's commits that must also touch a file before its
/// absence is reported, the same floor the overlay puts on a pair's coupling.
const EXPECTED_SHARE: f32 = 0.3;

/// A missing co-change worth claiming, with what it rests on.
pub(crate) struct Expected<'a> {
    pub(crate) row: &'a query::MissingCoChange,
    /// `(together, of)`, see [`cochange_counts`].
    pub(crate) counts: Option<(u32, u32)>,
    /// `together / of`: how often the changed file moved with this one.
    pub(crate) share: Option<f32>,
}

/// The missing co-changes to report, by share of the changed file's commits,
/// and how many were too weak to claim (#180).
///
/// A pair's score is shared commits over the *smaller* file's count, so a file
/// that changed 6 times, each time beside a `main.rs` that changed 59 times,
/// scores 1.0 from both sides. Seen from a diff to `main.rs` it is a 10% event.
/// A row whose counts cannot be read keeps its place: unknown is not weak.
pub(crate) fn expected_cochanges<'a>(
    missing: &'a [query::MissingCoChange],
    commits: &HashMap<String, u32>,
) -> (Vec<Expected<'a>>, usize) {
    let all: Vec<Expected> = missing
        .iter()
        .map(|row| {
            let counts = cochange_counts(row, commits);
            let share = counts.map(|(together, of)| together as f32 / of.max(1) as f32);
            Expected { row, counts, share }
        })
        .collect();
    let before = all.len();
    let mut kept: Vec<Expected> = all
        .into_iter()
        .filter(|e| e.share.is_none_or(|s| s >= EXPECTED_SHARE))
        .collect();
    kept.sort_by(|a, b| {
        let key = |e: &Expected| e.share.unwrap_or(-1.0);
        key(b)
            .total_cmp(&key(a))
            .then(b.row.score.total_cmp(&a.row.score))
            .then(a.row.node.module_path.cmp(&b.row.node.module_path))
    });
    let weak = before - kept.len();
    (kept, weak)
}

/// Files that usually move with the diff and did not, most often first, each
/// with the changed file that predicts it and the counts behind the claim
/// (#193). `weak` counts the pairs left out for moving with it too rarely.
pub(crate) fn missing_cochange(
    missing: &[query::MissingCoChange],
    commits: &HashMap<String, u32>,
) -> Value {
    let (kept, weak) = expected_cochanges(missing, commits);
    let rows: Vec<Value> = kept
        .iter()
        .take(MISSING_SHOWN)
        .map(|e| {
            json!({
                "module": e.row.node.module_path,
                "partner": e.row.partner,
                "score": e.row.score,
                "share": e.share,
                "together": e.counts.map(|c| c.0),
                "partner_commits": e.counts.map(|c| c.1),
                "module_commits": commits.get(&e.row.node.module_path),
            })
        })
        .collect();
    json!({ "shown": rows.len(), "total": kept.len(), "weak": weak, "files": rows })
}

/// A reference to a name its in-repo target does not define, with the symbol
/// holding it (#195).
pub(crate) fn dangling_row(graph: &InMemoryGraph, d: &ir::Dangling) -> Value {
    json!({
        "name": d.name,
        "reference": format!("{:?}", d.kind),
        "confidence": d.confidence,
        "module": d.module_path,
        "line": d.site.start_line,
        "holder": graph.get(d.src).map(|n| n.name.clone()),
        "target_module": d.target_module,
    })
}

/// Dangling references, cut to `limit` with the cut reported.
pub(crate) fn dangling(graph: &InMemoryGraph, records: &[&ir::Dangling], limit: usize) -> Value {
    let rows: Vec<Value> = records
        .iter()
        .take(limit)
        .map(|d| dangling_row(graph, d))
        .collect();
    // without `known` an old index's empty list reads as "nothing dangles"
    json!({
        "shown": rows.len(),
        "total": records.len(),
        "known": graph.unresolved_recorded(),
        "dangling": rows,
    })
}

/// Cross-service calls no indexed provider serves, cut to `limit` (#197).
pub(crate) fn unserved(graph: &InMemoryGraph, records: &[ir::Unserved], limit: usize) -> Value {
    let rows: Vec<Value> = records
        .iter()
        .take(limit)
        .map(|u| {
            json!({
                "key": u.key.to_string(),
                "transport": format!("{:?}", u.key.transport),
                "module": u.module_path,
                "line": u.line,
                "holder": graph.get(u.src).map(|n| n.name.clone()),
            })
        })
        .collect();
    json!({
        "shown": rows.len(),
        "total": records.len(),
        "known": graph.unresolved_recorded(),
        "calls": rows,
    })
}

/// Every dangling reference in the graph, most certain first.
pub(crate) fn dangling_ranked(graph: &InMemoryGraph) -> Vec<&ir::Dangling> {
    let mut records: Vec<&ir::Dangling> = graph.dangling().iter().collect();
    records.sort_by(|a, b| {
        b.confidence
            .total_cmp(&a.confidence)
            .then(a.module_path.cmp(&b.module_path))
            .then(a.site.start_line.cmp(&b.site.start_line))
            .then(a.name.cmp(&b.name))
    });
    records
}

fn site_rows(graph: &InMemoryGraph, sites: &[crate::basediff::Site]) -> Vec<Value> {
    sites
        .iter()
        .map(|s| {
            json!({
                "module": s.module,
                "line": s.line,
                "holder": graph.get(s.caller).map(|n| n.name.clone()),
            })
        })
        .collect()
}

fn arity(sig: &lang::arity::Signature) -> Value {
    json!({ "params": sig.params, "min": sig.min, "max": sig.max })
}

/// What the diff changed relative to the base version of each file (#196).
pub(crate) fn base_diff(graph: &InMemoryGraph, d: &crate::basediff::BaseDiff) -> Value {
    json!({
        "deleted": d.deleted.iter().map(|x| row(&x.def, json!({
            "callers": site_rows(graph, &x.callers),
        }))).collect::<Vec<_>>(),
        "signature_changed": d.signatures.iter().map(|x| row(&x.def, json!({
            "old": arity(&x.old),
            "new": arity(&x.new),
            "callers_outside_diff": site_rows(graph, &x.callers_outside),
        }))).collect::<Vec<_>>(),
        "arity_mismatch": d.arity.iter().map(|x| row(&x.def, json!({
            "call": site_rows(graph, std::slice::from_ref(&x.site)).remove(0),
            "args": x.args,
            "old": arity(&x.old),
            "new": arity(&x.new),
        }))).collect::<Vec<_>>(),
        "calls_changed": d.calls.iter().map(|x| row(&x.def, json!({
            "gained": x.gained,
            "lost": x.lost,
        }))).collect::<Vec<_>>(),
        "removed_routes": d.removed_routes.iter().map(|x| json!({
            "key": x.key.to_string(),
            "module": x.module,
            "consumers": site_rows(graph, &x.consumers),
        })).collect::<Vec<_>>(),
        "new_unserved": d.new_unserved.iter().map(|x| json!({
            "key": x.key.to_string(),
            "call": site_rows(graph, std::slice::from_ref(&x.site)).remove(0),
        })).collect::<Vec<_>>(),
    })
}
