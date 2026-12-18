//! Decision queries over the in-memory graph (v2). `impact` computes a
//! risk-ranked blast radius from a change, as a **bounded weighted diffusion**
//! over dependency edges (reverse direction) — the convergent alternative to the
//! naive path-sum, and the fix for `neighbors --in` fan-out. See docs/06-risk-and-queries.md.

use ir::{Edge, EdgeKind, Node, NodeKind, SymbolId};
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};
use store::InMemoryGraph;

/// One node reached by a change, with how strongly it's impacted.
pub struct ImpactHit {
    pub node: Node,
    /// propagated reachability weight in (0,1]: confidence × edge-kind factor ×
    /// per-hop decay, along the best path. A ranking input, not a certainty.
    pub weight: f32,
    /// How sure the graph is that this dependency exists at all: the product of
    /// the edge confidences along the same best path (the edge's own confidence
    /// at depth 1). Unlike `weight` it carries no decay, so a direct call
    /// extracted at 0.95 reads 0.95 rather than 0.81 (#187).
    pub confidence: f32,
    /// weight × (1 + risk.composite) — the ranking key
    pub score: f32,
    pub depth: usize,
    pub via: EdgeKind,
    /// The symbol this hit was reached *from* on its best path.
    ///
    /// Without it a result is a flat list: `depth` and `via` say how far and along
    /// what kind of edge, but not from where, so no client can draw the blast radius
    /// as a graph. Points at a seed when `depth == 1`.
    pub from: SymbolId,
}

/// A blast radius, and what it cost to report it.
pub struct Impact {
    /// Ranked hits, at most `budget` of them.
    pub hits: Vec<ImpactHit>,
    /// How many nodes the diffusion actually reached, before the budget cut.
    /// Reported so a truncated answer never looks like a complete one.
    pub reached: usize,
    /// Every test the diffusion reached, nearest first, before the budget cut:
    /// the tests to run after making this change (#192).
    pub tests: Vec<TestHit>,
}

/// A test that reaches a changed symbol, and how many hops away it is.
#[derive(Clone)]
pub struct TestHit {
    pub node: Node,
    pub depth: usize,
}

/// How the tests reach a changed symbol.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Coverage {
    /// A test exercises the symbol itself.
    Direct,
    /// Tests reach it only through other code.
    Transitive,
    /// No test reaches it within the diffusion.
    None,
    /// The graph has no tests to judge by (#36).
    Unknown,
}

impl Coverage {
    /// The word a payload carries.
    pub fn as_str(self) -> &'static str {
        match self {
            Coverage::Direct => "direct",
            Coverage::Transitive => "transitive",
            Coverage::None => "none",
            Coverage::Unknown => "unknown",
        }
    }
}

/// Per-hop decay: distant dependents matter less.
const DECAY: f32 = 0.85;
/// Below this propagated weight, stop expanding.
const EPSILON: f32 = 0.02;

/// How strongly a change propagates *backwards* across each edge kind
/// (dependents of the changed symbol). Co-change is the git signal.
fn kind_weight(kind: EdgeKind) -> f32 {
    match kind {
        // a boundary call is a call: the process it crosses does not make the
        // dependency weaker, and the uncertainty about *which* handler already
        // lives in the edge's confidence
        EdgeKind::Calls | EdgeKind::GraphqlCall | EdgeKind::HttpCall => 1.0,
        // a reference is a real dependency even when it is a type mention rather
        // than a call; what is uncertain about it lives in the edge's confidence
        // (servers that can only answer `references` supply it at 0.7), so it is
        // not discounted twice here
        EdgeKind::References => 0.9,
        EdgeKind::DbQuery | EdgeKind::Implements | EdgeKind::Extends => 0.9,
        // a handler is unreachable if the declaration that mounts it changes; the
        // dependency is as real as a call, and what is uncertain lives in the
        // edge's confidence
        EdgeKind::Serves => 0.9,
        EdgeKind::Imports => 0.7,
        EdgeKind::ChangesWith => 0.6,
        _ => 0.5,
    }
}

/// Risk-ranked blast radius of changing `seeds`. Returns up to `budget` hits,
/// highest `score` first, with a stable tie-break on SymbolId so the ranking is
/// deterministic. (A tie node's reported `depth`/`via` provenance may vary when
/// two equal-weight paths reach it; the score and order do not.)
pub fn impact(graph: &InMemoryGraph, seeds: &[SymbolId], budget: usize) -> Impact {
    // best propagated weight + (depth, via, from, confidence) per reached node
    let mut best: HashMap<SymbolId, (f32, usize, EdgeKind, SymbolId, f32)> = HashMap::new();
    let mut heap: BinaryHeap<QItem> = BinaryHeap::new();
    for &s in seeds {
        heap.push(QItem {
            weight: 1.0,
            id: s,
            depth: 0,
            confidence: 1.0,
        });
    }

    while let Some(QItem {
        weight,
        id,
        depth,
        confidence,
    }) = heap.pop()
    {
        // dependents = edges pointing INTO `id`
        for e in graph.in_edges(id) {
            let c = e.confidence.max(0.0);
            let w = weight * c * kind_weight(e.kind) * DECAY;
            if w < EPSILON {
                continue;
            }
            let improved = best.get(&e.src).is_none_or(|&(bw, ..)| w > bw);
            if improved {
                best.insert(e.src, (w, depth + 1, e.kind, id, confidence * c));
                heap.push(QItem {
                    weight: w,
                    id: e.src,
                    depth: depth + 1,
                    confidence: confidence * c,
                });
            }
        }
    }

    // drop the seeds themselves, attach nodes + risk, rank
    let seed_set: std::collections::HashSet<SymbolId> = seeds.iter().copied().collect();
    let mut hits: Vec<ImpactHit> = best
        .into_iter()
        .filter(|(id, _)| !seed_set.contains(id))
        .filter_map(|(id, (weight, depth, via, from, confidence))| {
            let node = graph.get(id)?.clone();
            let score = weight * (1.0 + node.risk.composite);
            Some(ImpactHit {
                node,
                weight,
                confidence,
                score,
                depth,
                via,
                from,
            })
        })
        .collect();

    hits.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then(a.node.id.0.cmp(&b.node.id.0)) // stable tie-break
    });
    let reached = hits.len();
    // collected before the cut: a budget sized for dependents must not decide
    // which tests the caller is told to run
    let mut tests: Vec<TestHit> = hits
        .iter()
        .filter(|h| is_test_side(graph, h.node.id))
        .map(|h| TestHit {
            node: h.node.clone(),
            depth: h.depth,
        })
        .collect();
    tests.sort_by(|a, b| a.depth.cmp(&b.depth).then(a.node.id.0.cmp(&b.node.id.0)));
    hits.truncate(budget);
    Impact {
        hits,
        reached,
        tests,
    }
}

/// Is this symbol part of the test side — something with a `Tests` edge going out?
fn is_test_side(graph: &InMemoryGraph, id: SymbolId) -> bool {
    graph
        .out_edges(id)
        .iter()
        .any(|e: &Edge| e.kind == EdgeKind::Tests)
}

/// Does anything test this symbol? Either direction: which way a `Tests` edge
/// points is the linker's convention, not a fact about the symbol.
fn has_test_edge(graph: &InMemoryGraph, id: SymbolId) -> bool {
    graph
        .in_edges(id)
        .iter()
        .chain(graph.out_edges(id))
        .any(|e: &Edge| e.kind == EdgeKind::Tests)
}

/// The set of module paths reachable from `seeds` within `depth` over the given
/// edge kinds. Used to measure file-level coupling (a file's symbols reach
/// another file's symbols). Static edges link functions/modules, not module↔module.
pub fn reachable_modules(
    graph: &InMemoryGraph,
    seeds: &[SymbolId],
    kinds: &[EdgeKind],
    depth: usize,
) -> std::collections::HashSet<String> {
    use store::Dir;
    let mut set = std::collections::HashSet::new();
    for &s in seeds {
        for h in graph.neighbors(s, Dir::Out, Some(kinds), depth) {
            set.insert(h.node.module_path.clone());
        }
    }
    set
}

// ── path ──────────────────────────────────────────────────────────────────

/// One step of a path: the edge taken, and the node it lands on.
pub struct Step {
    pub edge: Edge,
    pub node: Node,
}

/// A route from one symbol to another, with how much of the claim survives it.
pub struct Route {
    pub steps: Vec<Step>,
    /// product of the edge confidences — a five-hop route of 0.9s is not a 0.9 claim
    pub confidence: f32,
}

/// Routes from `from` to `to` along dependency direction, shortest first.
///
/// This is the question the graph exists to answer and could not: "how does this page
/// reach that table?" needed one `neighbors` call per hop, and the answer had to be
/// assembled by hand — and where a name is ambiguous (`get` is seven resolvers) the
/// hops could not even be attributed to each other.
///
/// Bounded DFS rather than BFS: every route is wanted, not just one per node, and the
/// depth cap is what keeps that finite. Deterministic — edges are expanded in
/// (dst, site) order and routes are ranked by (length, −confidence, ids).
pub fn paths(
    graph: &InMemoryGraph,
    from: SymbolId,
    to: SymbolId,
    max_depth: usize,
    limit: usize,
) -> Vec<Route> {
    let mut found: Vec<Route> = Vec::new();
    let mut on_path: HashSet<SymbolId> = HashSet::new();
    on_path.insert(from);
    let mut steps: Vec<Step> = Vec::new();
    walk(
        graph,
        from,
        to,
        max_depth,
        &mut on_path,
        &mut steps,
        &mut found,
    );

    found.sort_by(|a, b| {
        a.steps
            .len()
            .cmp(&b.steps.len())
            .then(b.confidence.total_cmp(&a.confidence))
            .then_with(|| {
                let ids = |r: &Route| r.steps.iter().map(|s| s.node.id.0).collect::<Vec<_>>();
                ids(a).cmp(&ids(b))
            })
    });
    found.truncate(limit);
    found
}

fn walk(
    graph: &InMemoryGraph,
    at: SymbolId,
    to: SymbolId,
    left: usize,
    on_path: &mut HashSet<SymbolId>,
    steps: &mut Vec<Step>,
    found: &mut Vec<Route>,
) {
    if left == 0 || found.len() >= MAX_ROUTES {
        return;
    }
    let mut out: Vec<&Edge> = graph.out_edges(at).iter().collect();
    out.sort_by(|a, b| {
        a.dst
            .0
            .cmp(&b.dst.0)
            .then(a.site.start_line.cmp(&b.site.start_line))
    });
    for e in out {
        // a co-change edge is a statistical companion, not a route anything travels
        if e.kind == EdgeKind::ChangesWith || !on_path.insert(e.dst) {
            continue;
        }
        if let Some(node) = graph.get(e.dst) {
            steps.push(Step {
                edge: e.clone(),
                node: node.clone(),
            });
            if e.dst == to {
                found.push(Route {
                    confidence: steps.iter().map(|s| s.edge.confidence).product(),
                    steps: steps
                        .iter()
                        .map(|s| Step {
                            edge: s.edge.clone(),
                            node: s.node.clone(),
                        })
                        .collect(),
                });
            } else {
                walk(graph, e.dst, to, left - 1, on_path, steps, found);
            }
            steps.pop();
        }
        on_path.remove(&e.dst);
    }
}

/// Stop enumerating here. A hub symbol can sit on thousands of routes, and nobody
/// reads the four-thousandth — but a silent stop would look like "there are no more".
const MAX_ROUTES: usize = 2000;

// ── review_focus ──────────────────────────────────────────────────────────

/// A changed symbol worth reviewing, with why.
pub struct FocusItem {
    pub node: Node,
    pub review_priority: f32,
    pub downstream: usize, // impacted-node count
    /// lines of this symbol the diff touched
    pub changed_lines: u32,
    pub reasons: Vec<String>,
    /// How the tests reach this symbol.
    pub coverage: Coverage,
    /// The nearest test that reaches it, when one does.
    pub nearest_test: Option<TestHit>,
}

/// A file that usually changes with one the diff touches, but not this time.
///
/// A bare path gave the reader nothing to judge it by, and 41 of them were
/// skipped as a block (#193). The partner and the score say which change
/// predicts it and how strongly.
#[derive(Clone)]
pub struct MissingCoChange {
    /// The absent file's module node.
    pub node: Node,
    /// The changed file it is most strongly coupled to.
    pub partner: String,
    /// That pair's coupling score: shared commits over the smaller file's count.
    pub score: f32,
}

pub struct ReviewResult {
    pub focus: Vec<FocusItem>,
    /// how many symbols the diff touched before `budget` truncated `focus`. A
    /// caller that doesn't say so reads as "the diff touched this many" (#41).
    pub total: usize,
    /// files that historically co-change with a changed file but are absent here
    /// (CodeScene's "absence of expected change" bug smell), strongest coupling
    /// first
    pub missing_cochange: Vec<MissingCoChange>,
    /// changed symbols no test reaches. A symbol tested only through its callers
    /// is not here: "no direct test" read as "untested" when nearly every test
    /// reaches code through a public entry point (#192).
    pub untested: Vec<Node>,
    /// The tests that reach any changed symbol, nearest first, deduplicated:
    /// what to run before trusting the change.
    pub tests_to_run: Vec<TestHit>,
    /// References in the changed files to names their in-repo target does not
    /// define, most certain first (#195).
    pub dangling: Vec<ir::Dangling>,
    /// Cross-service calls in the changed files that no indexed provider serves,
    /// by file and line (#197).
    pub unserved: Vec<ir::Unserved>,
    /// Reasons most changed symbols share, said once for the diff instead of on
    /// every row, where they could not help pick a row (#194).
    pub notes: Vec<String>,
    /// whether this graph knows about tests at all. False means `untested` is
    /// empty because nothing could be determined, not because everything is
    /// covered — the two read identically otherwise (#36).
    pub tests_known: bool,
}

/// Changed lines per symbol, each line credited to exactly one symbol: the
/// innermost one with a definition site containing it.
///
/// Crediting every symbol whose span overlapped a change reported one edit
/// several times: adding a method also "changed" the 245-line trait around it,
/// and an edit on line 1 added a row for the whole file, whose module node spans
/// 1-1 (#190). A field is part of its container's shape, so its lines go to the
/// container. Lines no symbol contains are top-level code (imports, module
/// statements) and go to the file's module node.
///
/// A pure deletion (`deleted`: the line the removed block sat after, and its
/// length) leaves no line to credit. It belongs to the innermost symbol that
/// contains both lines around the gap: deleting a null check from a function
/// changed that function, and `review` used to miss it entirely (#191).
fn credit_lines(
    graph: &InMemoryGraph,
    changed: &HashMap<String, Vec<(u32, u32)>>,
    deleted: &HashMap<String, Vec<(u32, u32)>>,
) -> HashMap<SymbolId, u32> {
    let mut by_file: HashMap<&str, Vec<&Node>> = HashMap::new();
    for node in graph.nodes() {
        if changed.contains_key(&node.module_path) || deleted.contains_key(&node.module_path) {
            by_file
                .entry(node.module_path.as_str())
                .or_default()
                .push(node);
        }
    }
    let empty: Vec<(u32, u32)> = Vec::new();
    let paths: std::collections::BTreeSet<&String> = changed.keys().chain(deleted.keys()).collect();
    let mut credit: HashMap<SymbolId, u32> = HashMap::new();
    for path in paths {
        let nodes = by_file.get(path.as_str()).map_or(&[][..], Vec::as_slice);
        let module = nodes.iter().find(|n| is_module(n)).map(|n| n.id);
        let sites: Vec<(u32, u32, SymbolId)> = nodes
            .iter()
            .filter(|n| !is_module(n) && n.kind != NodeKind::Field)
            .flat_map(|n| {
                n.definition_spans()
                    .map(move |sp| (sp.start_line, sp.end_line, n.id))
            })
            .collect();
        // the innermost site containing lines lo..=hi: the shortest; among equals
        // the later start is the nested one, and the id makes the choice total
        let owner_of = |lo: u32, hi: u32| -> Option<SymbolId> {
            sites
                .iter()
                .filter(|&&(s, e, _)| s <= lo && hi <= e)
                .min_by_key(|&&(s, e, id)| (e - s, std::cmp::Reverse(s), id.0))
                .map(|&(_, _, id)| id)
                .or(module)
        };
        for &(rs, re) in changed.get(path).unwrap_or(&empty) {
            for line in rs..=re {
                if let Some(id) = owner_of(line, line) {
                    *credit.entry(id).or_insert(0) += 1;
                }
            }
        }
        // the gap a deletion left sits between line `after` and the next one
        for &(after, count) in deleted.get(path).unwrap_or(&empty) {
            if let Some(id) = owner_of(after, after.saturating_add(1)) {
                *credit.entry(id).or_insert(0) += count;
            }
        }
    }
    credit
}

/// The node standing for a whole file rather than a declaration in it.
fn is_module(n: &Node) -> bool {
    matches!(n.kind, NodeKind::Module | NodeKind::File)
}

/// What share of the symbol this diff rewrote, 0..1, from the lines credited
/// to it.
///
/// Every other term in the ranking looks backwards — dependents, churn,
/// bug-density — so a function *added* by the diff under review scores at the
/// floor no matter how much logic it carries. On ripple's own v0.1.2..v0.2.0 that
/// put the largest new function at rank 11 of 37, under a one-line registry entry
/// with a big blast radius (#42). This is the one term that reads the change
/// itself: rewriting a whole function is worth twice a one-line touch of it.
/// A module node's span says nothing about the file's length, so top-level
/// edits count as a patch, never a rewrite.
fn rewrite_share(sym: &Node, credited: u32) -> f32 {
    if is_module(sym) {
        return 0.0;
    }
    let lines: u32 = sym
        .definition_spans()
        .map(|s| s.end_line.saturating_sub(s.start_line).saturating_add(1))
        .sum();
    (credited as f32 / lines.max(1) as f32).min(1.0)
}

/// Rank the symbols touched by a diff (`changed`: file → changed line ranges,
/// keyed by module_path) for review, by risk × downstream blast radius × how much
/// of the symbol the diff rewrote. Also surfaces missing-co-change and untested
/// changes. See docs/06-risk-and-queries.md.
/// How much of its score a changed symbol keeps for living on the test side.
///
/// Test scaffolding scores well on every input review focus has: a capture helper
/// is long (33 changed lines), it is reached from every test in its module, and it
/// sits in a file with real churn. Six near-identical copies of one such helper
/// once filled the top of `ripple review` on this repo's own branch while the
/// change to bare-call resolution sat fourth (#123).
///
/// Down-weighted rather than dropped: a changed test is worth seeing, it is just
/// never the thing to read first. The factor is set so a helper at the very top of
/// an unweighted ranking lands below the production changes it was burying, and no
/// lower — a rewritten test file should still outrank an untouched one.
const TEST_SIDE_WEIGHT: f32 = 0.25;

pub fn review_focus(
    graph: &InMemoryGraph,
    changed: &HashMap<String, Vec<(u32, u32)>>,
    deleted: &HashMap<String, Vec<(u32, u32)>>,
    budget: usize,
    scope: &str,
) -> ReviewResult {
    // changed symbols = the symbols credited with a changed line. Every definition
    // site counts: Elixir's multi-clause functions and reopened classes are one
    // symbol written several times, and reading only the primary span made editing
    // the second clause drop the function from the review entirely.
    let credit = credit_lines(graph, changed, deleted);
    let mut changed_syms: Vec<Node> = credit
        .keys()
        .filter_map(|id| graph.get(*id).cloned())
        .collect();
    changed_syms.sort_by_key(|n| n.id.0);

    // a graph with no Tests edge cannot tell tested from untested, and flagging
    // every row is the same as flagging none (#36). Asked per root: in a multi-root
    // index one repo's tests used to answer for a repo that has none.
    let tests_known = graph
        .edges()
        .filter(|e| e.kind == EdgeKind::Tests)
        .any(|e| {
            graph
                .get(e.src)
                .is_some_and(|n| n.module_path.starts_with(scope))
        });

    let mut focus = Vec::new();
    let mut untested = Vec::new();
    let mut to_run: HashMap<SymbolId, TestHit> = HashMap::new();
    for sym in &changed_syms {
        // unbounded on purpose: the diffusion already stops itself at EPSILON, so
        // this is the true blast radius, not a 200-capped sample of it. A budget
        // here truncated every hub to exactly "200 downstream" and summed
        // `down_weight` over the same cut, flattening the ranking precisely among
        // the widely-depended-on symbols review exists to surface (#57).
        let imp = impact(graph, &[sym.id], usize::MAX);
        let downstream = imp.reached;
        // a test that breaks is how you find out, not damage — the same rule
        // `overlay::score_structure` applies to fanout, so the two agree (#42).
        // The hit stays in `impact`'s own answer: "your test will break" is worth
        // knowing, it just isn't reach.
        let down_weight: f32 = imp
            .hits
            .iter()
            .filter(|h| !is_test_side(graph, h.node.id))
            .map(|h| h.weight)
            .sum();
        let changed_lines = credit.get(&sym.id).copied().unwrap_or(0);
        let review_priority = (1.0 + sym.risk.composite)
            * (1.0 + down_weight.ln_1p())
            * (1.0
                + (changed_lines as f32).ln_1p() * (0.5 + 0.5 * rewrite_share(sym, changed_lines)))
            * if sym.is_test { TEST_SIDE_WEIGHT } else { 1.0 };

        let mut reasons = Vec::new();
        if sym.risk.bug_density > 0.6 {
            reasons.push(format!("high bug-density ({:.2})", sym.risk.bug_density));
        }
        if sym.risk.churn > 0.6 {
            reasons.push(format!("high churn ({:.2})", sym.risk.churn));
        }
        if downstream > 0 {
            reasons.push(format!("{downstream} downstream"));
        }
        if changed_lines > 0 {
            reasons.push(format!("{changed_lines} lines changed"));
        }
        for t in &imp.tests {
            let nearer = to_run
                .get(&t.node.id)
                .is_none_or(|have| t.depth < have.depth);
            if nearer {
                to_run.insert(t.node.id, t.clone());
            }
        }
        let nearest_test = imp.tests.first().cloned();
        let coverage = if !tests_known {
            Coverage::Unknown
        } else if has_test_edge(graph, sym.id) {
            Coverage::Direct
        } else if nearest_test.is_some() {
            Coverage::Transitive
        } else {
            Coverage::None
        };
        match (coverage, &nearest_test) {
            (Coverage::None, _) => {
                reasons.push("untested".into());
                untested.push(sym.clone());
            }
            (Coverage::Transitive, Some(t)) => reasons.push(format!(
                "no direct test (nearest: {}, depth {})",
                t.node.name, t.depth
            )),
            _ => {}
        }

        focus.push(FocusItem {
            node: sym.clone(),
            review_priority,
            downstream,
            changed_lines,
            reasons,
            coverage,
            nearest_test,
        });
    }
    let mut tests_to_run: Vec<TestHit> = to_run.into_values().collect();
    tests_to_run.sort_by(|a, b| a.depth.cmp(&b.depth).then(a.node.id.0.cmp(&b.node.id.0)));
    let notes = lift_shared_reasons(&mut focus);
    focus.sort_by(|a, b| {
        b.review_priority
            .total_cmp(&a.review_priority)
            .then(a.node.id.0.cmp(&b.node.id.0))
    });
    let total = focus.len();
    focus.truncate(budget);

    // missing co-change: files co-changing with a changed file but not in the
    // diff, each credited to the changed file it is most strongly coupled to
    let mut strongest: HashMap<SymbolId, MissingCoChange> = HashMap::new();
    let in_diff = |p: &str| changed.contains_key(p) || deleted.contains_key(p);
    let mut paths: Vec<&String> = changed.keys().chain(deleted.keys()).collect();
    paths.sort();
    paths.dedup();
    for path in paths {
        let module = SymbolId::module(path);
        for e in graph.out_edges(module) {
            if e.kind != EdgeKind::ChangesWith || e.confidence < 0.5 {
                continue;
            }
            let Some(n) = graph.get(e.dst) else {
                continue;
            };
            if in_diff(&n.module_path) {
                continue;
            }
            let stronger = strongest
                .get(&e.dst)
                .is_none_or(|have| e.confidence > have.score);
            if stronger {
                strongest.insert(
                    e.dst,
                    MissingCoChange {
                        node: n.clone(),
                        partner: path.clone(),
                        score: e.confidence,
                    },
                );
            }
        }
    }
    let mut missing: Vec<MissingCoChange> = strongest.into_values().collect();

    // deterministic order (both built from HashMap iteration)
    missing.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then(a.node.module_path.cmp(&b.node.module_path))
    });
    untested.sort_by_key(|n| n.id.0);

    let mut dangling: Vec<ir::Dangling> = graph
        .dangling()
        .iter()
        // the far end counts too: deleting a function leaves its importers in
        // untouched files dangling, and those are the callers the diff broke
        .filter(|d| in_diff(&d.module_path) || in_diff(&d.target_module))
        .cloned()
        .collect();
    dangling.sort_by(|a, b| {
        b.confidence
            .total_cmp(&a.confidence)
            .then(a.module_path.cmp(&b.module_path))
            .then(a.site.start_line.cmp(&b.site.start_line))
    });

    let unserved: Vec<ir::Unserved> = graph
        .unserved()
        .iter()
        .filter(|u| in_diff(&u.module_path))
        .cloned()
        .collect();

    ReviewResult {
        focus,
        total,
        dangling,
        unserved,
        missing_cochange: missing,
        untested,
        tests_to_run,
        notes,
        tests_known,
    }
}

/// The risk reasons whose thresholds are repo-wide percentiles, and so can be
/// true of every row in an actively developed area.
const LIFTABLE_REASONS: [&str; 2] = ["high churn", "high bug-density"];

/// Take reasons most rows share off the rows and return them as diff-level
/// notes. A reason on 10 of 12 rows ("high churn (0.99)" on ripple's own
/// `review HEAD~4`) cannot help choose which row to open (#194). The scores
/// stay on each row's node; only the sentence moves. Small diffs keep their
/// reasons: with three rows, sharing one says little about the rest of the repo.
fn lift_shared_reasons(focus: &mut [FocusItem]) -> Vec<String> {
    const MIN_ROWS: usize = 4;
    if focus.len() < MIN_ROWS {
        return Vec::new();
    }
    let mut notes = Vec::new();
    for prefix in LIFTABLE_REASONS {
        let has = |f: &FocusItem| f.reasons.iter().any(|r| r.starts_with(prefix));
        let sharing = focus.iter().filter(|f| has(f)).count();
        if sharing * 2 <= focus.len() {
            continue;
        }
        for f in focus.iter_mut() {
            f.reasons.retain(|r| !r.starts_with(prefix));
        }
        notes.push(format!(
            "{prefix} on {sharing} of {} changed symbols, so it is not repeated per row",
            focus.len()
        ));
    }
    notes
}

// ── locate: natural-language task → entrypoint seeds ───────────────────────

/// One place to start work, with why it surfaced and what it touches.
pub struct Seed {
    pub node: Node,
    /// Which field carried each matched task word (`route:login`, `name:verify`),
    /// so the agent gets the reason, not just the rank.
    pub why: Vec<String>,
    /// Dependents (in-degree) — a cheap, stable proxy for how central the symbol is.
    pub centrality: usize,
    /// Summed lexical match strength across the task words.
    pub lexical: u32,
    /// One-hop blast-radius preview: the top dependents of this seed, so an agent
    /// sees "start here, and this is what it touches" without a second call.
    pub touches: Vec<Touch>,
}

/// A dependent shown in a seed's blast preview.
pub struct Touch {
    pub node: Node,
    pub via: EdgeKind,
}

/// Ranked entrypoints for a task, and how many candidates the ranking chose among.
pub struct Located {
    pub seeds: Vec<Seed>,
    /// Candidates with a non-zero text match, before the budget cut.
    pub total: usize,
    /// The budget cut fell inside a run of equally-ranked candidates: the tail is
    /// arbitrary among them, so an agent should widen rather than trust the order.
    pub ambiguous: bool,
}

/// Split identifiers and prose into lowercase word tokens — on non-alphanumerics
/// (`review_focus`, `auth/login`) and on camelCase humps (`getUserId` →
/// `get user id`) — then strip a trailing plural `s` so "tokens" reaches `token`.
pub fn tokenize(s: &str) -> Vec<String> {
    split_words(s).iter().map(|w| singular(w)).collect()
}

/// The word split without stemming — on non-alphanumerics and camelCase humps,
/// lowercased. `tokenize` stems each of these; `locate` keeps the unstemmed form
/// to name the reason (`name:focus`, not the clipped `name:focu`).
fn split_words(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;
    for ch in s.chars() {
        if ch.is_alphanumeric() {
            if ch.is_uppercase() && prev_lower && !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            cur.extend(ch.to_lowercase());
            prev_lower = ch.is_lowercase();
        } else {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            prev_lower = false;
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Grammatical filler and the canonical "implement X" verb — words a task sentence
/// carries that name no code. Left in, `a`/`the`/`into` substring-match almost every
/// symbol, drowning the ranking and inflating the candidate count. Code verbs
/// (`get`, `set`, `add`, `create`) are deliberately *not* here: they are real names.
const STOPWORDS: &[&str] = &[
    "a",
    "an",
    "the",
    "to",
    "of",
    "in",
    "on",
    "at",
    "by",
    "for",
    "and",
    "or",
    "as",
    "is",
    "are",
    "be",
    "it",
    "its",
    "this",
    "that",
    "with",
    "into",
    "from",
    "after",
    "before",
    "when",
    "where",
    "how",
    "what",
    "which",
    "then",
    "than",
    "so",
    "if",
    "no",
    "not",
    "implement",
    "please",
];

/// Is this a task word worth matching? Drops stopwords and one-character tokens
/// (a lone `a`/`s` substring-matches everything and means nothing).
fn is_signal(word: &str) -> bool {
    word.len() >= 2 && !STOPWORDS.contains(&word)
}

/// Trivial de-pluralization: drop a trailing `s` on a word long enough not to be
/// an initialism, but keep `ss` (class, address). Deterministic, no model.
fn singular(word: &str) -> String {
    if word.len() > 3 && word.ends_with('s') && !word.ends_with("ss") {
        word[..word.len() - 1].to_owned()
    } else {
        word.to_owned()
    }
}

/// Is this task word written as a code identifier (`getAuthSession`, `run_ci`)
/// rather than as prose? Decided by shape alone: an inner capital or an underscore.
/// Short ones are left out, since `a_b` squashes to something any name could equal.
fn is_identifier(word: &str) -> bool {
    let chars: Vec<char> = word.chars().collect();
    let shaped = chars.contains(&'_')
        || chars
            .windows(2)
            .any(|p| p[0].is_lowercase() && p[1].is_uppercase());
    shaped && chars.iter().filter(|c| c.is_alphanumeric()).count() >= 4
}

/// An identifier with its casing and separators removed, so one name compares
/// equal across conventions: `UploadFileDialog`, `upload_file_dialog` and
/// `upload-file-dialog` are all `uploadfiledialog`.
fn squash(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// A path's file name without its extensions.
fn file_stem(path: &str) -> &str {
    let file = path.rsplit('/').next().unwrap_or(path);
    file.split('.').next().unwrap_or(file)
}

/// Score `node` against each of the task `terms`: one entry per term, zero where
/// it does not match, plus which field carried each hit. All zeros means drop it.
/// A route word weighs most (a URL is a deliberate name for a feature), then the
/// symbol name, then module/qualified, then prose in the doc comment.
fn locate_score(node: &Node, terms: &[(String, String)]) -> (Vec<u32>, Vec<String>) {
    let name_tokens = tokenize(&node.name);
    let module_tokens = tokenize(&node.module_path);
    let route_tokens = node.route_path.as_deref().map(tokenize).unwrap_or_default();
    let doc_tokens = node.doc.as_deref().map(tokenize).unwrap_or_default();
    let name_lower = node.name.to_lowercase();
    let qualified_lower = node.qualified_name.to_lowercase();

    let mut points = Vec::with_capacity(terms.len());
    let mut why: Vec<String> = Vec::new();
    for (t, raw) in terms {
        let (pts, field) = if route_tokens.iter().any(|w| w == t) {
            (5, "route")
        } else if name_tokens.iter().any(|w| w == t) {
            (4, "name")
        } else if name_lower.contains(t.as_str()) {
            (2, "name")
        } else if module_tokens.iter().any(|w| w == t) || qualified_lower.contains(t.as_str()) {
            (2, "module")
        } else if doc_tokens.iter().any(|w| w == t) {
            (1, "doc")
        } else {
            (0, "")
        };
        if pts > 0 {
            why.push(format!("{field}:{raw}"));
        }
        points.push(pts);
    }
    (points, why)
}

/// Rank starting points for a natural-language task across the whole graph.
///
/// The text match decides the order: each matched word counts by how rare it is
/// in this graph, and a symbol matching more of the task outranks one matching a
/// single word well. Centrality and risk only order symbols the text cannot tell
/// apart. They used to be fused in as equals, which let a hub that matched one
/// common word (`Error`, 19 000 dependents, `module:user`) outrank the one function
/// whose name carried four of the task's words. The top `budget` seeds each carry
/// a one-hop blast-radius preview. See docs/07.
pub fn locate(graph: &InMemoryGraph, task: &str, budget: usize) -> Located {
    // stemmed for matching, raw kept alongside so a reason reads `name:focus`;
    // stopwords and lone letters are dropped so the sentence's grammar is not matched,
    // and a repeated word is counted once so "login login" does not inflate the score
    let mut seen_terms: HashSet<String> = HashSet::new();
    let terms: Vec<(String, String)> = split_words(task)
        .into_iter()
        .filter(|raw| is_signal(raw))
        .map(|raw| (singular(&raw), raw))
        .filter(|(stem, _)| seen_terms.insert(stem.clone()))
        .collect();
    if terms.is_empty() {
        return Located {
            seeds: Vec::new(),
            total: 0,
            ambiguous: false,
        };
    }

    struct Cand<'a> {
        node: &'a Node,
        points: Vec<u32>,
        why: Vec<String>,
        centrality: usize,
    }
    let mut graph_size = 0usize;
    let mut matched_by = vec![0usize; terms.len()];
    let mut cands: Vec<Cand> = Vec::new();
    for n in graph.nodes() {
        graph_size += 1;
        let (points, why) = locate_score(n, &terms);
        if points.iter().all(|&p| p == 0) {
            continue;
        }
        for (count, &p) in matched_by.iter_mut().zip(&points) {
            *count += usize::from(p > 0);
        }
        cands.push(Cand {
            node: n,
            points,
            why,
            centrality: graph.in_edges(n.id).len(),
        });
    }
    let total = cands.len();
    if cands.is_empty() {
        return Located {
            seeds: Vec::new(),
            total: 0,
            ambiguous: false,
        };
    }

    // a word half the graph matches (`get`, `page`, the project's own name) says
    // little about where to start; one that five symbols match says a lot
    let rarity: Vec<f32> = matched_by
        .iter()
        .map(|&m| (1.0 + graph_size as f32 / m.max(1) as f32).ln())
        .collect();
    // strength of the matches times how much of the task they cover, so four words
    // matched beat one word matched in a stronger field
    let text: Vec<f32> = cands
        .iter()
        .map(|c| {
            let (mut strength, mut coverage) = (0f32, 0f32);
            for (&p, &r) in c.points.iter().zip(&rarity) {
                if p > 0 {
                    strength += p as f32 * r;
                    coverage += r;
                }
            }
            strength * coverage
        })
        .collect();

    // RRF over the two graph signals: each contributes 1/(K + rank). Competition
    // ranking, not ordinal: candidates equal on a signal share a rank, so two
    // indistinguishable matches get an identical score, which is what makes a tie
    // detectable instead of silently broken by the sort's own arbitrary order.
    const K: f32 = 60.0;
    let n = cands.len();
    let mut structural = vec![0f32; n];
    let tie = |a: &Cand, b: &Cand| a.node.id.0.cmp(&b.node.id.0);
    let mut fuse = |cmp: &dyn Fn(&Cand, &Cand) -> Ordering, eq: &dyn Fn(&Cand, &Cand) -> bool| {
        let mut order: Vec<usize> = (0..n).collect();
        order.sort_by(|&a, &b| cmp(&cands[a], &cands[b]).then_with(|| tie(&cands[a], &cands[b])));
        let mut rank = 0usize;
        for pos in 0..n {
            if pos > 0 && !eq(&cands[order[pos]], &cands[order[pos - 1]]) {
                rank = pos;
            }
            structural[order[pos]] += 1.0 / (K + rank as f32);
        }
    };
    fuse(&|a, b| b.centrality.cmp(&a.centrality), &|a, b| {
        a.centrality == b.centrality
    });
    fuse(
        &|a, b| b.node.risk.composite.total_cmp(&a.node.risk.composite),
        &|a, b| a.node.risk.composite.total_cmp(&b.node.risk.composite) == Ordering::Equal,
    );

    // a task that *is* a symbol's name asks for that symbol: `locate run_ci` split
    // into `run` + `ci` and let a dozen central test helpers named `run` bury the
    // exact match (#135). Exact names go first, still in ranked order among themselves.
    //
    // The same holds for an identifier written inside a longer task: in
    // `getAuthSession server session suspended player` the split words `get`,
    // `auth`, `session` each match hundreds of symbols, and the one symbol spelled
    // `getAuthSession` came back below `getFragmentData`. A file named for the
    // identifier counts too (`UploadFileDialog` is `upload-file-dialog.tsx`).
    let query = task.trim();
    let identifiers: Vec<String> = task
        .split_whitespace()
        .filter(|w| is_identifier(w))
        .map(squash)
        .collect();
    let exact = |c: &Cand| {
        c.node.name == query
            || c.node.qualified_name == query
            || (!identifiers.is_empty() && {
                let name = if c.node.kind == ir::NodeKind::Module {
                    squash(file_stem(&c.node.module_path))
                } else {
                    squash(&c.node.name)
                };
                identifiers.contains(&name)
            })
    };
    let key = |a: usize, b: usize| {
        exact(&cands[b])
            .cmp(&exact(&cands[a]))
            .then(text[b].total_cmp(&text[a]))
            .then(structural[b].total_cmp(&structural[a]))
    };
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&a, &b| key(a, b).then_with(|| tie(&cands[a], &cands[b])));

    let ambiguous =
        budget >= 1 && n > budget && key(order[budget - 1], order[budget]) == Ordering::Equal;

    let seeds = order
        .iter()
        .take(budget)
        .map(|&i| {
            let c = &cands[i];
            // reuse the blast-radius engine, tiny budget — the preview is a teaser,
            // not the full impact an agent runs once it has picked a seed
            let touches = impact(graph, &[c.node.id], 3)
                .hits
                .into_iter()
                .map(|h| Touch {
                    node: h.node,
                    via: h.via,
                })
                .collect();
            Seed {
                node: c.node.clone(),
                why: c.why.clone(),
                centrality: c.centrality,
                lexical: c.points.iter().sum(),
                touches,
            }
        })
        .collect();

    Located {
        seeds,
        total,
        ambiguous,
    }
}

struct QItem {
    weight: f32,
    id: SymbolId,
    depth: usize,
    /// product of edge confidences along the path that pushed this item
    confidence: f32,
}
impl PartialEq for QItem {
    fn eq(&self, o: &Self) -> bool {
        self.weight == o.weight
    }
}
impl Eq for QItem {}
impl Ord for QItem {
    fn cmp(&self, o: &Self) -> Ordering {
        self.weight.total_cmp(&o.weight) // max-heap on weight
    }
}
impl PartialOrd for QItem {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ir::{NodeKind, Span};

    fn span() -> Span {
        Span {
            start_line: 1,
            start_col: 1,
            end_line: 1,
            end_col: 1,
        }
    }

    fn node(module: &str, name: &str) -> Node {
        Node {
            id: SymbolId::of(module, name),
            kind: NodeKind::Function,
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

    fn calls(src: &Node, dst: &Node) -> Edge {
        Edge {
            src: src.id,
            dst: dst.id,
            kind: EdgeKind::Calls,
            confidence: 1.0,
            site: span(),
            source: ir::EdgeSource::Extracted,
        }
    }

    fn edge(src: &Node, dst: &Node, kind: EdgeKind, confidence: f32) -> Edge {
        Edge {
            src: src.id,
            dst: dst.id,
            kind,
            confidence,
            site: span(),
            source: ir::EdgeSource::Extracted,
        }
    }

    /// A direct call extracted at 0.95 has to read 0.95, not the decayed ranking
    /// weight, and a two-hop dependency multiplies the confidences of both edges
    /// without any decay (#187).
    #[test]
    fn impact_confidence_is_the_path_product_without_decay() {
        let (a, b, c) = (node("a.ts", "a"), node("b.ts", "b"), node("c.ts", "c"));
        let graph = InMemoryGraph::from_parts(
            vec![a.clone(), b.clone(), c.clone()],
            vec![
                edge(&b, &a, EdgeKind::Calls, 0.95),
                edge(&c, &b, EdgeKind::Calls, 0.5),
            ],
        );
        let imp = impact(&graph, &[a.id], 10);
        let hit = |n: &Node| imp.hits.iter().find(|h| h.node.id == n.id).unwrap();
        assert!((hit(&b).confidence - 0.95).abs() < 1e-6);
        assert!(hit(&b).weight < hit(&b).confidence, "weight decays");
        assert!((hit(&c).confidence - 0.475).abs() < 1e-6);
        assert_eq!(hit(&c).depth, 2);
    }

    /// The front-to-DB question: a page reaches a table through a resolver and a
    /// context function, and the route has to come back as one answer with the
    /// confidence of the whole chain — not one `neighbors` call per hop.
    #[test]
    fn a_route_crosses_every_hop_and_multiplies_its_confidence() {
        let page = node("page.tsx", "Page");
        let resolver = node("resolver.ex", "get");
        let context = node("posts.ex", "get_post");
        let schema = node("post.ex", "Post");
        let cochange = node("unrelated.ex", "Unrelated");
        let graph = InMemoryGraph::from_parts(
            vec![
                page.clone(),
                resolver.clone(),
                context.clone(),
                schema.clone(),
                cochange.clone(),
            ],
            vec![
                edge(&page, &resolver, EdgeKind::GraphqlCall, 0.9),
                edge(&resolver, &context, EdgeKind::Calls, 0.9),
                edge(&context, &schema, EdgeKind::DbQuery, 0.85),
                // a companion, not a route: nothing travels a co-change edge
                edge(&page, &cochange, EdgeKind::ChangesWith, 1.0),
                edge(&cochange, &schema, EdgeKind::ChangesWith, 1.0),
            ],
        );

        let routes = paths(&graph, page.id, schema.id, 6, 3);
        assert_eq!(routes.len(), 1, "one real route, and not the co-change one");
        let hops: Vec<&str> = routes[0]
            .steps
            .iter()
            .map(|s| s.node.name.as_str())
            .collect();
        assert_eq!(hops, vec!["get", "get_post", "Post"]);
        assert!(
            (routes[0].confidence - 0.9 * 0.9 * 0.85).abs() < 1e-6,
            "a three-hop route of 0.9s is not a 0.9 claim: {}",
            routes[0].confidence
        );

        // the depth cap is what makes enumeration finite
        assert!(paths(&graph, page.id, schema.id, 2, 3).is_empty());
    }

    /// A hit has to say where it was reached from, and a truncated answer has to say
    /// how much it dropped — otherwise a budgeted result reads as a complete one.
    #[test]
    fn a_hit_names_its_parent_and_a_cut_answer_says_so() {
        let target = node("a.ts", "target");
        let mid = node("b.ts", "mid");
        let outer = node("c.ts", "outer");
        let other = node("d.ts", "other");
        let graph = InMemoryGraph::from_parts(
            vec![target.clone(), mid.clone(), outer.clone(), other.clone()],
            vec![
                calls(&mid, &target),
                calls(&outer, &mid),
                calls(&other, &target),
            ],
        );

        let all = impact(&graph, &[target.id], 20);
        assert_eq!(all.reached, 3);
        assert_eq!(all.hits.len(), 3);

        let parent_of = |name: &str| {
            all.hits
                .iter()
                .find(|h| h.node.name == name)
                .map(|h| h.from)
                .expect("hit")
        };
        assert_eq!(parent_of("mid"), target.id, "depth 1 points at the seed");
        assert_eq!(parent_of("other"), target.id);
        assert_eq!(
            parent_of("outer"),
            mid.id,
            "depth 2 points at the node it was reached through, not the seed"
        );

        let cut = impact(&graph, &[target.id], 1);
        assert_eq!(cut.hits.len(), 1);
        assert_eq!(cut.reached, 3, "the budget must not hide what was reached");
    }

    /// review's downstream count is the true blast radius, not a budget-capped
    /// sample: the old `impact(.., 200)` printed a flat "200 downstream" for every
    /// hub while `impact <sym>` reported 341, and summed the ranking weight over the
    /// same cut so a 200-reach symbol and a 2000-reach one scored alike (#57).
    #[test]
    fn review_downstream_is_the_untruncated_reach() {
        let hub = node("hub.ts", "hub");
        let leaf = node("leaf.ts", "leaf");
        let d1 = node("d1.ts", "d1");
        let d2 = node("d2.ts", "d2");
        let d3 = node("d3.ts", "d3");
        let graph = InMemoryGraph::from_parts(
            vec![
                hub.clone(),
                leaf.clone(),
                d1.clone(),
                d2.clone(),
                d3.clone(),
            ],
            vec![calls(&d1, &hub), calls(&d2, &hub), calls(&d3, &hub)],
        );
        let changed: HashMap<String, Vec<(u32, u32)>> = [
            ("hub.ts".to_owned(), vec![(1, 1)]),
            ("leaf.ts".to_owned(), vec![(1, 1)]),
        ]
        .into_iter()
        .collect();

        let r = review_focus(&graph, &changed, &HashMap::new(), 10, "");
        let hub_item = r.focus.iter().find(|f| f.node.name == "hub").expect("hub");
        let leaf_item = r
            .focus
            .iter()
            .find(|f| f.node.name == "leaf")
            .expect("leaf");
        // review's number is exactly impact's own untruncated answer, not a cap
        assert_eq!(
            hub_item.downstream,
            impact(&graph, &[hub.id], usize::MAX).reached
        );
        assert_eq!(hub_item.downstream, 3);
        assert_eq!(leaf_item.downstream, 0);
        // and the wider blast radius ranks higher, which the flattened sum lost
        assert!(hub_item.review_priority > leaf_item.review_priority);
        assert!(
            hub_item.reasons.iter().any(|s| s == "3 downstream"),
            "the reason carries the true count: {:?}",
            hub_item.reasons
        );
    }

    /// Every other term looks backwards, so a function the diff *adds* scored at
    /// the floor: on ripple's own v0.1.2..v0.2.0 the largest new function ranked
    /// 11 of 37, under a one-line registry entry (#42).
    #[test]
    fn a_rewritten_symbol_outranks_a_one_line_touch_of_its_neighbour() {
        let mut big = node("a.ts", "rewritten");
        big.span.end_line = 60;
        let mut small = node("a.ts", "grazed");
        small.span.start_line = 100;
        small.span.end_line = 160;

        let graph = InMemoryGraph::from_parts(vec![big.clone(), small.clone()], Vec::new());
        // the whole of one, a single line of the other
        let changed = HashMap::from([("a.ts".to_owned(), vec![(1, 60), (100, 100)])]);

        let r = review_focus(&graph, &changed, &HashMap::new(), 10, "");
        let names: Vec<&str> = r.focus.iter().map(|f| f.node.name.as_str()).collect();
        assert_eq!(names, vec!["rewritten", "grazed"]);

        let lines: Vec<u32> = r.focus.iter().map(|f| f.changed_lines).collect();
        assert_eq!(lines, vec![60, 1], "and the count is reported, not implied");
    }

    /// One edit is one row. Adding a method used to also report the 245-line trait
    /// around it, and an edit on line 1 added a whole-file row because the module
    /// node spans 1-1 (#190).
    #[test]
    fn a_changed_line_is_credited_to_the_innermost_symbol() {
        let mut module = node("lib.rs", "lib.rs");
        module.id = SymbolId::module("lib.rs");
        module.kind = NodeKind::Module;
        let mut container = node("lib.rs", "Adapter");
        container.kind = NodeKind::Interface;
        (container.span.start_line, container.span.end_line) = (5, 40);
        let mut method = node("lib.rs", "Adapter.names");
        (method.span.start_line, method.span.end_line) = (10, 14);
        let mut field = node("lib.rs", "Adapter.kind");
        field.kind = NodeKind::Field;
        (field.span.start_line, field.span.end_line) = (6, 6);
        let graph = InMemoryGraph::from_parts(
            vec![module.clone(), container.clone(), method.clone(), field],
            Vec::new(),
        );
        let row = |lines: Vec<(u32, u32)>| {
            let changed = HashMap::from([("lib.rs".to_owned(), lines)]);
            let r = review_focus(&graph, &changed, &HashMap::new(), 10, "");
            r.focus
                .iter()
                .map(|f| (f.node.name.clone(), f.changed_lines))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            row(vec![(1, 1)]),
            vec![("lib.rs".to_owned(), 1)],
            "top level"
        );
        assert_eq!(row(vec![(11, 12)]), vec![("Adapter.names".to_owned(), 2)]);
        assert_eq!(
            row(vec![(6, 6)]),
            vec![("Adapter".to_owned(), 1)],
            "a field's line belongs to its container"
        );
        let mut both = row(vec![(9, 11)]);
        both.sort();
        assert_eq!(
            both,
            vec![("Adapter".to_owned(), 1), ("Adapter.names".to_owned(), 2)],
            "the container keeps only the line no member covers"
        );
    }

    /// Deleting lines from a function changes it, though no line of it is left to
    /// point at: git reports such a hunk with zero new lines, and `review` skipped
    /// it (#191). A deletion between two functions belongs to neither.
    #[test]
    fn a_pure_deletion_inside_a_symbol_marks_it_changed() {
        let mut guard = node("a.ts", "guard");
        (guard.span.start_line, guard.span.end_line) = (1, 10);
        let mut next = node("a.ts", "next");
        (next.span.start_line, next.span.end_line) = (11, 20);
        let graph = InMemoryGraph::from_parts(vec![guard.clone(), next], Vec::new());
        let none = HashMap::new();

        let inside = HashMap::from([("a.ts".to_owned(), vec![(4, 3)])]);
        let r = review_focus(&graph, &none, &inside, 10, "");
        assert_eq!(r.focus.len(), 1);
        assert_eq!(r.focus[0].node.id, guard.id);
        assert_eq!(
            r.focus[0].changed_lines, 3,
            "the deleted lines are the change"
        );

        let between = HashMap::from([("a.ts".to_owned(), vec![(10, 5)])]);
        assert!(review_focus(&graph, &none, &between, 10, "")
            .focus
            .is_empty());
    }

    /// Review reports a dangling reference at either end of the diff: one in a
    /// changed file, and one in an untouched file whose import names a changed
    /// file, which is how a deleted function's callers show up (#195).
    #[test]
    fn review_reports_dangling_references_at_both_ends_of_the_diff() {
        let mut f = node("a.ts", "f");
        (f.span.start_line, f.span.end_line) = (1, 10);
        let record = |module: &str, target: &str, name: &str, confidence: f32| ir::Dangling {
            src: f.id,
            module_path: module.to_owned(),
            name: name.to_owned(),
            target_module: target.to_owned(),
            kind: ir::DanglingKind::Import,
            site: f.span,
            confidence,
        };
        let mut graph = InMemoryGraph::from_parts(vec![f.clone()], Vec::new());
        graph.set_dangling(vec![
            record("a.ts", "x.ts", "inChanged", 0.6),
            record("b.ts", "a.ts", "deletedHere", 0.9),
            record("c.ts", "d.ts", "elsewhere", 0.9),
        ]);
        let changed = HashMap::from([("a.ts".to_owned(), vec![(2, 2)])]);
        let r = review_focus(&graph, &changed, &HashMap::new(), 10, "");
        let names: Vec<&str> = r.dangling.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["deletedHere", "inChanged"], "most certain first");
    }

    /// A symbol with several definition sites is ordinary code — Elixir's
    /// multi-clause functions, a reopened class. Reading only the primary span made
    /// editing the second clause drop the function from the review entirely.
    #[test]
    fn a_second_definition_site_is_still_the_same_changed_symbol() {
        let mut multi = node("players.ex", "kind");
        multi.span = ir::Span {
            start_line: 10,
            start_col: 1,
            end_line: 10,
            end_col: 40,
        };
        multi.extra_spans = vec![ir::Span {
            start_line: 20,
            start_col: 1,
            end_line: 20,
            end_col: 40,
        }];
        let graph = InMemoryGraph::from_parts(vec![multi], Vec::new());

        for line in [10, 20] {
            let changed = HashMap::from([("players.ex".to_owned(), vec![(line, line)])]);
            let r = review_focus(&graph, &changed, &HashMap::new(), 10, "");
            assert_eq!(
                r.focus.len(),
                1,
                "editing the clause at line {line} must still name the function"
            );
            assert_eq!(r.focus[0].changed_lines, 1);
        }
    }

    /// A symbol only reached by tests through its caller is covered, not
    /// "untested"; the old label read a missing direct edge as missing coverage
    /// (#192). The test that reaches it is named, and listed to run.
    #[test]
    fn coverage_follows_tests_through_callers() {
        let at = |name: &str, line: u32| {
            let mut n = node("lib.rs", name);
            (n.span.start_line, n.span.end_line) = (line, line + 5);
            n
        };
        let (inner, outer, lonely) = (at("credit", 1), at("build", 11), at("lonely", 21));
        let mut t = node("tests/build.rs", "builds_a_graph");
        t.is_test = true;
        let graph = InMemoryGraph::from_parts(
            vec![inner.clone(), outer.clone(), lonely.clone(), t.clone()],
            vec![
                calls(&outer, &inner),
                edge(&t, &outer, EdgeKind::Tests, 1.0),
                calls(&t, &outer),
            ],
        );
        let changed = HashMap::from([("lib.rs".to_owned(), vec![(1, 30)])]);
        let r = review_focus(&graph, &changed, &HashMap::new(), 10, "");
        let of = |name: &str| r.focus.iter().find(|f| f.node.name == name).unwrap();

        assert_eq!(of("build").coverage, Coverage::Direct);
        assert_eq!(of("credit").coverage, Coverage::Transitive);
        assert_eq!(
            of("credit")
                .nearest_test
                .as_ref()
                .map(|t| (t.node.name.as_str(), t.depth)),
            Some(("builds_a_graph", 2))
        );
        assert_eq!(of("lonely").coverage, Coverage::None);
        let untested: Vec<&str> = r.untested.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(untested, vec!["lonely"]);
        let run: Vec<(&str, usize)> = r
            .tests_to_run
            .iter()
            .map(|t| (t.node.name.as_str(), t.depth))
            .collect();
        assert_eq!(
            run,
            vec![("builds_a_graph", 1)],
            "deduplicated at its nearest"
        );
    }

    /// A missing co-change names the changed file that predicts it and the
    /// pair's score, strongest first; a bare path gave nothing to judge (#193).
    #[test]
    fn a_missing_cochange_names_its_partner_and_score() {
        let module = |path: &str| {
            let mut n = node(path, path);
            n.id = SymbolId::module(path);
            n.kind = NodeKind::Module;
            n
        };
        let (a, b, weak, strong) = (
            module("a.rs"),
            module("b.rs"),
            module("weak.rs"),
            module("strong.rs"),
        );
        let graph = InMemoryGraph::from_parts(
            vec![a.clone(), b.clone(), weak.clone(), strong.clone()],
            vec![
                edge(&a, &weak, EdgeKind::ChangesWith, 0.6),
                edge(&b, &weak, EdgeKind::ChangesWith, 0.8),
                edge(&a, &strong, EdgeKind::ChangesWith, 0.9),
                edge(&a, &b, EdgeKind::ChangesWith, 0.9),
            ],
        );
        let changed = HashMap::from([
            ("a.rs".to_owned(), vec![(1, 1)]),
            ("b.rs".to_owned(), vec![(1, 1)]),
        ]);
        let r = review_focus(&graph, &changed, &HashMap::new(), 10, "");
        let got: Vec<(&str, &str, f32)> = r
            .missing_cochange
            .iter()
            .map(|m| (m.node.module_path.as_str(), m.partner.as_str(), m.score))
            .collect();
        assert_eq!(
            got,
            vec![("strong.rs", "a.rs", 0.9), ("weak.rs", "b.rs", 0.8)],
            "b.rs is in the diff, so it is not missing"
        );
    }

    /// A reason most rows share is said once for the diff, not on every row:
    /// "high churn" on 10 of 12 rows tells the reader nothing about which to
    /// open (#194). A reason only some rows have stays on them.
    #[test]
    fn a_reason_most_rows_share_becomes_a_diff_note() {
        let nodes: Vec<Node> = (0..5)
            .map(|i| {
                let mut n = node("a.ts", &format!("f{i}"));
                (n.span.start_line, n.span.end_line) = (i * 10 + 1, i * 10 + 5);
                n.risk.churn = 0.9;
                n.risk.bug_density = if i == 0 { 0.9 } else { 0.1 };
                n
            })
            .collect();
        let graph = InMemoryGraph::from_parts(nodes, Vec::new());
        let changed = HashMap::from([("a.ts".to_owned(), vec![(1, 50)])]);
        let r = review_focus(&graph, &changed, &HashMap::new(), 10, "");
        assert!(r
            .focus
            .iter()
            .all(|f| !f.reasons.iter().any(|s| s.starts_with("high churn"))));
        assert_eq!(r.notes.len(), 1, "{:?}", r.notes);
        assert!(
            r.notes[0].starts_with("high churn on 5 of 5"),
            "{:?}",
            r.notes
        );
        let f0 = r.focus.iter().find(|f| f.node.name == "f0").unwrap();
        assert!(f0.reasons.iter().any(|s| s.starts_with("high bug-density")));
    }

    /// One repository's tests used to answer for another's: `tests_known` scanned
    /// the whole multi-root graph, so a repo with no tests at all still had every
    /// row flagged `untested` as if that meant something (#36).
    #[test]
    fn tests_are_known_per_root_not_per_index() {
        let tested = node("web/src/util.ts", "getPath");
        let test_fn = node("web/src/util.test.ts", "runs");
        let untested = node("api/src/client.ts", "send");
        let tests_edge = edge(&test_fn, &tested, EdgeKind::Tests, 0.8);
        let graph = InMemoryGraph::from_parts(vec![tested, test_fn, untested], vec![tests_edge]);

        let web = HashMap::from([("web/src/util.ts".to_owned(), vec![(1, 1)])]);
        assert!(review_focus(&graph, &web, &HashMap::new(), 10, "web/").tests_known);

        let api = HashMap::from([("api/src/client.ts".to_owned(), vec![(1, 1)])]);
        let r = review_focus(&graph, &api, &HashMap::new(), 10, "api/");
        assert!(
            !r.tests_known,
            "the other repo's tests say nothing about this one"
        );
        assert!(
            r.untested.is_empty() && !r.focus[0].reasons.iter().any(|s| s == "untested"),
            "and nothing is flagged on a judgement that cannot be made"
        );
    }

    /// A truncated focus list that reports its own length reads as "the diff
    /// touched this much" — on a real release diff that hid 22 of 37 (#41).
    #[test]
    fn review_reports_how_many_changed_symbols_the_budget_cut() {
        let nodes: Vec<Node> = (0..5)
            .map(|i| {
                let mut n = node("a.ts", &format!("f{i}"));
                n.span.start_line = i + 1;
                n.span.end_line = i + 1;
                n
            })
            .collect();
        let graph = InMemoryGraph::from_parts(nodes, Vec::new());
        let changed = HashMap::from([("a.ts".to_owned(), vec![(1, 5)])]);

        let r = review_focus(&graph, &changed, &HashMap::new(), 2, "");
        assert_eq!(r.focus.len(), 2, "budget still truncates");
        assert_eq!(r.total, 5, "and the count survives the truncation");

        let all = review_focus(&graph, &changed, &HashMap::new(), 20, "");
        assert_eq!(all.focus.len(), 5);
        assert_eq!(all.total, 5, "nothing cut, nothing to report");
    }

    /// A capture helper and the resolution change it was burying score the same on
    /// every input review focus has — same churn, same changed lines, same reach —
    /// so nothing but the test-side flag can separate them. Six such helpers once
    /// filled the top of `ripple review` on this repo's own branch (#123).
    #[test]
    fn a_changed_test_helper_ranks_below_identical_production_code() {
        let prod = node("crates/resolve/src/lib.rs", "resolve_bare");
        let mut helper = node("crates/lang/src/cpp/mod.rs", "captures");
        helper.is_test = true;
        let graph = InMemoryGraph::from_parts(vec![helper.clone(), prod.clone()], Vec::new());
        let changed = HashMap::from([
            ("crates/resolve/src/lib.rs".to_owned(), vec![(1, 1)]),
            ("crates/lang/src/cpp/mod.rs".to_owned(), vec![(1, 1)]),
        ]);

        let r = review_focus(&graph, &changed, &HashMap::new(), 10, "");
        assert_eq!(r.focus.len(), 2, "the helper is down-weighted, not dropped");
        assert_eq!(
            r.focus[0].node.id,
            prod.id,
            "production code reads first: {:?}",
            r.focus
                .iter()
                .map(|f| (&f.node.name, f.review_priority))
                .collect::<Vec<_>>()
        );
        assert!(
            r.focus[1].review_priority < r.focus[0].review_priority,
            "and the helper scores strictly lower"
        );
    }

    #[test]
    fn tokenize_splits_camel_snake_and_strips_plurals() {
        assert_eq!(tokenize("getUserId"), ["get", "user", "id"]);
        assert_eq!(tokenize("auth/login.ts"), ["auth", "login", "ts"]);
        // trailing plural dropped, but `ss` kept
        assert_eq!(tokenize("tokens class"), ["token", "class"]);
        // de-pluralization is crude (it also clips "focus" → "focu"), but it runs
        // on both the query and the field, so an exact token still meets its match
        assert_eq!(tokenize("review_focus"), tokenize("reviewFocus"));
    }

    /// A task word that names a URL must reach the handler even though its function
    /// name says none of the word — that is the whole point of stamping route_path.
    #[test]
    fn locate_reaches_a_handler_through_its_route() {
        let mut handler = node("api/auth.ex", "handle");
        handler.route_path = Some("auth login".to_owned());
        let unrelated = node("api/other.ex", "handle");
        let graph = InMemoryGraph::from_parts(vec![handler.clone(), unrelated], Vec::new());

        let r = locate(&graph, "implement login", 10);
        assert_eq!(r.seeds.len(), 1, "only the routed handler matches 'login'");
        assert_eq!(r.seeds[0].node.id, handler.id);
        assert!(r.seeds[0].why.iter().any(|w| w == "route:login"));
    }

    /// Prose in a doc comment is the weakest but real signal — a symbol named
    /// nothing like the task is still reachable through what it documents.
    #[test]
    fn locate_matches_doc_comment_text() {
        let mut guard = node("api/mw.ts", "mw");
        guard.doc = Some("limits repeated login attempts".to_owned());
        let graph = InMemoryGraph::from_parts(vec![guard.clone()], Vec::new());

        let r = locate(&graph, "login attempts", 10);
        assert_eq!(r.seeds.len(), 1);
        assert_eq!(r.seeds[0].node.id, guard.id);
        assert!(r.seeds[0].why.iter().any(|w| w == "doc:login"));
    }

    /// A task sentence's grammar must not be matched: `a`/`the`/`into` would
    /// substring-hit nearly every symbol and drown the ranking.
    #[test]
    fn locate_ignores_stopwords_and_lone_letters() {
        let real = node("a.ts", "parse");
        // named only with words a task sentence carries; nothing real to match
        let noise = node("a.ts", "the");
        let graph = InMemoryGraph::from_parts(vec![real.clone(), noise.clone()], Vec::new());

        // only "parse" is signal; "the"/"a"/"into" and the lone "x" are dropped
        let r = locate(&graph, "parse the a file into x", 10);
        assert_eq!(r.seeds.len(), 1, "only the real word matched");
        assert_eq!(r.seeds[0].node.id, real.id);

        // a task made entirely of stopwords matches nothing at all
        assert!(locate(&graph, "the a of into", 10).seeds.is_empty());
    }

    /// The determinism invariant: two runs over the same graph agree exactly, so a
    /// diff of two `locate` outputs means something.
    #[test]
    fn locate_ranking_is_deterministic() {
        let nodes: Vec<Node> = (0..20)
            .map(|i| node("a.ts", &format!("login{i}")))
            .collect();
        let graph = InMemoryGraph::from_parts(nodes, Vec::new());

        let a = locate(&graph, "login", 8);
        let b = locate(&graph, "login", 8);
        let ids = |r: &Located| r.seeds.iter().map(|s| s.node.id.0).collect::<Vec<_>>();
        assert_eq!(ids(&a), ids(&b));
    }

    /// A budget that cuts through a run of identical candidates is flagged, and the
    /// total is reported so a thin ranking never reads as a confident one.
    #[test]
    fn locate_declares_a_tied_truncation() {
        // 10 indistinguishable matches: same name shape, no edges, no risk
        let nodes: Vec<Node> = (0..10)
            .map(|i| node("a.ts", &format!("login{i}")))
            .collect();
        let graph = InMemoryGraph::from_parts(nodes, Vec::new());

        let r = locate(&graph, "login", 3);
        assert_eq!(r.seeds.len(), 3);
        assert_eq!(r.total, 10);
        assert!(r.ambiguous, "the cut fell inside a tie");
    }

    /// Centrality breaks a lexical tie: two equally-named matches, the one more
    /// things depend on ranks first, because that is where work usually starts.
    #[test]
    fn locate_prefers_the_more_central_of_two_equal_matches() {
        let hub = node("a.ts", "login");
        let leaf = node("b.ts", "login");
        let d1 = node("a.ts", "d1");
        let d2 = node("a.ts", "d2");
        // d1, d2 depend on hub; nothing depends on leaf
        let graph = InMemoryGraph::from_parts(
            vec![hub.clone(), leaf.clone(), d1.clone(), d2.clone()],
            vec![calls(&d1, &hub), calls(&d2, &hub)],
        );

        let r = locate(&graph, "login", 2);
        assert_eq!(r.seeds[0].node.id, hub.id, "the hub outranks the leaf");
        assert_eq!(r.seeds[0].centrality, 2);
    }

    /// An identifier inside a longer task pins the symbol spelled that way: its
    /// split words alone each match more central symbols.
    #[test]
    fn locate_puts_an_identifier_named_in_the_task_first() {
        let target = node("src/server/fns/get-session.ts", "getAuthSession");
        let hub = node("src/generated/fragment-masking.ts", "getSessionPlayer");
        let mut file = node(
            "src/components/upload-file-dialog.tsx",
            "upload-file-dialog.tsx",
        );
        file.kind = NodeKind::Module;
        let mut nodes = vec![target.clone(), hub.clone(), file.clone()];
        let mut edges = Vec::new();
        for i in 0..20 {
            let caller = node("src/x.ts", &format!("c{i}"));
            edges.push(calls(&caller, &hub));
            nodes.push(caller);
        }
        let graph = InMemoryGraph::from_parts(nodes, edges);

        let r = locate(&graph, "getAuthSession server session suspended player", 2);
        assert_eq!(r.seeds[0].node.id, target.id);

        // a file is found by the identifier it is named for, whatever its casing
        let r = locate(&graph, "UploadFileDialog upload header", 1);
        assert_eq!(r.seeds[0].node.id, file.id);

        // prose words are not identifiers: `session` must not pin anything
        assert!(!is_identifier("session"));
        assert!(!is_identifier("a_b"));
    }

    /// A hub that matches one word of the task, and only through its path, used to
    /// outrank the function whose name carries the task: centrality and risk were
    /// fused in as equals of the text match.
    #[test]
    fn locate_ranks_the_text_match_above_a_hub() {
        let target = node("auth/firebase.go", "verify_id_token");
        let mut hub = node("user/errors.go", "Error");
        hub.risk.composite = 0.9;
        let mut nodes = vec![target.clone(), hub.clone()];
        let mut edges = Vec::new();
        for i in 0..40 {
            let caller = node("pkg/x.go", &format!("c{i}"));
            edges.push(calls(&caller, &hub));
            nodes.push(caller);
        }
        let graph = InMemoryGraph::from_parts(nodes, edges);

        let r = locate(&graph, "verify id token user", 2);
        assert_eq!(r.seeds[0].node.id, target.id);
        assert_eq!(r.seeds[1].node.id, hub.id, "the hub still surfaces, below");
    }

    /// A word most of the graph matches says little about where to start. With
    /// `page` on every symbol, the one named for the rare word leads, although both
    /// candidates match exactly one word in the same field.
    #[test]
    fn locate_weighs_a_rare_word_above_a_common_one() {
        let rare = node("src/a.ts", "sitemap");
        let mut nodes = vec![rare.clone()];
        let mut edges = Vec::new();
        for i in 0..10 {
            nodes.push(node(&format!("src/p{i}.ts"), "page"));
        }
        // the common matches are the central ones, so only rarity can lift `sitemap`
        let user = node("src/u.ts", "user");
        for common in &nodes[1..] {
            edges.push(calls(&user, common));
        }
        nodes.push(user);
        let graph = InMemoryGraph::from_parts(nodes, edges);

        let r = locate(&graph, "sitemap page", 3);
        assert_eq!(r.seeds[0].node.id, rare.id);
    }

    /// `locate run_ci` split into `run` + `ci`, and central helpers named `run`
    /// outranked the one symbol actually called `run_ci` (#135).
    #[test]
    fn locate_puts_an_exactly_named_symbol_first() {
        let target = node("src/commands.rs", "run_ci");
        let mut nodes = vec![target.clone()];
        let mut edges = Vec::new();
        // helpers that share the `run` token and are more central and riskier
        for (h, file) in ["tests/cli.rs", "tests/gate.rs", "tests/ci_flow.rs"]
            .iter()
            .enumerate()
        {
            let mut helper = node(file, "run");
            helper.risk.composite = 0.5;
            for i in 0..(5 + h) {
                let user = node(file, &format!("t{i}"));
                edges.push(calls(&user, &helper));
                nodes.push(user);
            }
            nodes.push(helper);
        }
        let graph = InMemoryGraph::from_parts(nodes, edges);

        let r = locate(&graph, "run_ci", 3);
        assert_eq!(r.seeds[0].node.id, target.id);
    }
}
