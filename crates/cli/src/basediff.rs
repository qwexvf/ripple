//! What a diff changed relative to the base version of each file it touched
//! (#196): symbols it deleted that are still referenced, signatures it changed
//! with callers outside the diff, calls whose argument count stopped fitting, and
//! the calls each changed symbol gained or lost.
//!
//! `review` otherwise sees only the symbols that exist after the change, so a
//! deleted function or an added required parameter was invisible. The base
//! version is parsed from git, the working tree from disk; both go through the
//! same extractor, so their symbol ids agree.

use anyhow::{Context, Result};
use ir::{EdgeKind, Node, NodeKind, Span, SymbolId};
use lang::arity::Signature;
use parse::{CachedFile, FileExtract, RefRec};
use std::cell::OnceCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use store::InMemoryGraph;

/// Where a symbol is referenced: the referencing symbol and the line.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Site {
    pub module: String,
    pub line: u32,
    pub caller: SymbolId,
}

/// A symbol the base had and the working tree does not, with what still uses it.
#[derive(Debug, Clone)]
pub(crate) struct Deleted {
    pub def: Node,
    pub callers: Vec<Site>,
}

/// A symbol whose parameter list changed, with the callers the diff did not touch.
#[derive(Debug, Clone)]
pub(crate) struct SignatureChange {
    pub def: Node,
    pub old: Signature,
    pub new: Signature,
    pub callers_outside: Vec<Site>,
}

/// A call whose argument count fit the old signature and does not fit the new.
#[derive(Debug, Clone)]
pub(crate) struct ArityBreak {
    pub def: Node,
    pub site: Site,
    pub args: u32,
    pub old: Signature,
    pub new: Signature,
}

/// Names a changed symbol calls now and did not before, and the reverse.
#[derive(Debug, Clone)]
pub(crate) struct CallDelta {
    pub def: Node,
    pub gained: Vec<String>,
    pub lost: Vec<String>,
}

/// A provider key the diff removed that a consumer still calls, with nothing
/// else serving it (#197).
#[derive(Debug, Clone)]
pub(crate) struct RemovedRoute {
    pub key: ir::RouteKey,
    /// The file that served it at the base.
    pub module: String,
    pub consumers: Vec<Site>,
}

/// A consumer call the diff added that no indexed provider serves.
#[derive(Debug, Clone)]
pub(crate) struct NewUnserved {
    pub key: ir::RouteKey,
    pub site: Site,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct BaseDiff {
    pub deleted: Vec<Deleted>,
    pub signatures: Vec<SignatureChange>,
    pub arity: Vec<ArityBreak>,
    pub calls: Vec<CallDelta>,
    pub removed_routes: Vec<RemovedRoute>,
    pub new_unserved: Vec<NewUnserved>,
}

/// What the comparison reads.
pub(crate) struct Inputs<'a> {
    pub root: &'a Path,
    pub tag: &'a str,
    pub base: Option<&'a str>,
    /// The diff with index-root-relative paths, before namespacing.
    pub diff: &'a overlay::DiffLines,
    /// The graph `review` answers from.
    pub current: &'a InMemoryGraph,
    /// Loads the last persisted index, which still holds the edges into a symbol
    /// the working tree deleted. `None` when `current` is that index (no `--sync`).
    pub prior: Option<&'a dyn Fn() -> Option<InMemoryGraph>>,
    /// Loads the extract cache, for the argument counts of calls in untouched
    /// files. Called only once a signature has changed: it deserializes every
    /// file's records.
    pub cache: &'a dyn Fn() -> HashMap<String, CachedFile>,
}

/// Definitions whose callers mean something: not the file, module or a field.
fn compared(n: &Node) -> bool {
    !matches!(n.kind, NodeKind::File | NodeKind::Module | NodeKind::Field)
}

fn within(outer: Span, line: u32, col: u32) -> bool {
    (outer.start_line, outer.start_col) <= (line, col)
        && (line, col) <= (outer.end_line, outer.end_col)
}

/// The innermost compared definition of `x` whose span holds `site`.
fn owner(x: &FileExtract, site: Span) -> Option<SymbolId> {
    x.defs
        .iter()
        .filter(|d| compared(d))
        .flat_map(|d| {
            std::iter::once(d.span)
                .chain(d.extra_spans.iter().copied())
                .map(move |s| (d.id, s))
        })
        .filter(|(_, s)| within(*s, site.start_line, site.start_col))
        // of nested spans holding one point, the innermost starts last
        .min_by_key(|(id, s)| {
            (
                std::cmp::Reverse((s.start_line, s.start_col)),
                (s.end_line, s.end_col),
                id.0,
            )
        })
        .map(|(id, _)| id)
}

/// The innermost compared definition of `x` whose lines hold `line`, or the
/// module when the line is top-level. Cross-service facts carry a line only.
fn owner_at_line(x: &FileExtract, module: &str, line: u32) -> SymbolId {
    x.defs
        .iter()
        .filter(|d| compared(d))
        .flat_map(|d| {
            std::iter::once(d.span)
                .chain(d.extra_spans.iter().copied())
                .map(move |s| (d.id, s))
        })
        .filter(|(_, s)| s.start_line <= line && line <= s.end_line)
        .min_by_key(|(id, s)| (std::cmp::Reverse(s.start_line), s.end_line, id.0))
        .map_or_else(|| SymbolId::module(module), |(id, _)| id)
}

/// The provider keys a file version declares, GraphQL aside.
fn provided(x: &Option<FileExtract>) -> Vec<&ir::RouteKey> {
    x.iter()
        .flat_map(|x| x.cross.provides.iter())
        .filter(|p| p.key.transport != ir::Transport::Graphql)
        .map(|p| &p.key)
        .collect()
}

/// The names `def` calls in `x`, value references excluded.
fn calls_of(x: &FileExtract, def: SymbolId) -> BTreeSet<String> {
    x.refs
        .iter()
        .filter(|r| !r.value && owner(x, r.site) == Some(def))
        .map(|r| r.name.clone())
        .collect()
}

fn signatures(x: &FileExtract) -> HashMap<SymbolId, &Signature> {
    x.signatures.iter().map(|s| (s.def, &s.signature)).collect()
}

/// Both versions of each file the diff touched, by module path. `None` on a side
/// means the file does not exist there (added, or deleted outright).
type Versions = Vec<(String, Option<FileExtract>, Option<FileExtract>)>;

fn read_versions(inp: &Inputs) -> Result<Versions> {
    let registry = lang::registry();
    let mut compiled = HashMap::new();
    let rels: BTreeSet<&str> = inp
        .diff
        .added
        .keys()
        .chain(inp.diff.deleted.keys())
        .chain(inp.diff.removed.iter())
        .map(String::as_str)
        .collect();
    let mut out = Vec::new();
    for rel in rels {
        let Some(adapter) = lang::adapter_for(&registry, Path::new(rel)) else {
            continue;
        };
        let module = resolve::namespace(inp.tag, rel);
        let mut extract = |src: &str| {
            parse::extract_source(src, adapter, &module, &registry, &mut compiled)
                .with_context(|| format!("parsing {rel}"))
        };
        let before = overlay::file_at(inp.root, inp.base, rel)
            .with_context(|| format!("reading {rel} at the base"))?
            .map(|src| extract(&src))
            .transpose()?;
        let after = match std::fs::read_to_string(inp.root.join(rel)) {
            Ok(src) => Some(extract(&src)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e).with_context(|| format!("reading {rel}")),
        };
        out.push((module, before, after));
    }
    Ok(out)
}

/// Compare every file the diff touched with its base version.
pub(crate) fn compare(inp: &Inputs) -> Result<BaseDiff> {
    let versions = read_versions(inp)?;
    let fresh: HashMap<&str, &FileExtract> = versions
        .iter()
        .filter_map(|(m, _, after)| after.as_ref().map(|a| (m.as_str(), a)))
        .collect();
    let in_diff: HashSet<&str> = versions.iter().map(|(m, _, _)| m.as_str()).collect();
    let ctx = Ctx {
        inp,
        fresh: &fresh,
        in_diff: &in_diff,
        prior: OnceCell::new(),
        cache: OnceCell::new(),
    };

    let mut out = BaseDiff::default();
    for (_, before, after) in &versions {
        let Some(before) = before else { continue };
        ctx.compare_file(before, after.as_ref(), &mut out);
    }
    ctx.compare_routes(&versions, &mut out);
    out.deleted.sort_by(|a, b| {
        b.callers
            .len()
            .cmp(&a.callers.len())
            .then(a.def.module_path.cmp(&b.def.module_path))
            .then(a.def.span.start_line.cmp(&b.def.span.start_line))
    });
    out.signatures.sort_by(|a, b| {
        b.callers_outside
            .len()
            .cmp(&a.callers_outside.len())
            .then(a.def.module_path.cmp(&b.def.module_path))
            .then(a.def.span.start_line.cmp(&b.def.span.start_line))
    });
    out.arity
        .sort_by(|a, b| a.site.cmp(&b.site).then(a.def.id.0.cmp(&b.def.id.0)));
    out.calls.sort_by(|a, b| {
        (&a.def.module_path, a.def.span.start_line)
            .cmp(&(&b.def.module_path, b.def.span.start_line))
    });
    Ok(out)
}

struct Ctx<'a> {
    inp: &'a Inputs<'a>,
    fresh: &'a HashMap<&'a str, &'a FileExtract>,
    in_diff: &'a HashSet<&'a str>,
    prior: OnceCell<Option<InMemoryGraph>>,
    cache: OnceCell<HashMap<String, CachedFile>>,
}

impl Ctx<'_> {
    /// Provider keys the diff removed that something still calls, and consumer
    /// calls it added that nothing serves. GraphQL is left out: its consumers are
    /// operations matched through the schema, not keys.
    fn compare_routes(&self, versions: &Versions, out: &mut BaseDiff) {
        let mut removed: Vec<(&ir::RouteKey, &str)> = Vec::new();
        let mut added: Vec<(&lang::cross::Consumes, &str, &FileExtract)> = Vec::new();
        for (module, before, after) in versions {
            let (was, is) = (provided(before), provided(after));
            removed.extend(
                was.into_iter()
                    .filter(|k| !is.contains(k))
                    .map(|k| (k, module.as_str())),
            );
            let Some(now) = after else { continue };
            let called: Vec<&ir::RouteKey> = before
                .iter()
                .flat_map(|b| b.cross.consumes.iter().map(|c| &c.key))
                .collect();
            added.extend(
                now.cross
                    .consumes
                    .iter()
                    .filter(|c| !called.contains(&&c.key))
                    .map(|c| (c, module.as_str(), now)),
            );
        }
        if removed.is_empty() && added.is_empty() {
            return;
        }
        removed.sort_by_key(|(k, m)| (m.to_string(), k.to_string()));
        removed.dedup();

        // every file as the working tree has it: the touched ones parsed fresh, the
        // rest from the cache (a touched file the diff deleted is in neither)
        let cache = self.cache.get_or_init(self.inp.cache);
        let mut files: Vec<(&str, &FileExtract)> = cache
            .iter()
            .filter(|(m, _)| !self.in_diff.contains(m.as_str()))
            .map(|(m, c)| (m.as_str(), &c.extract))
            .collect();
        files.extend(self.fresh.iter().map(|(m, x)| (*m, *x)));
        let served = |key: &ir::RouteKey| {
            files
                .iter()
                .any(|(_, x)| x.cross.provides.iter().any(|p| p.key.matches(key)))
        };

        for (key, module) in removed {
            let mut consumers = BTreeSet::new();
            for (m, x) in &files {
                for c in &x.cross.consumes {
                    if key.matches(&c.key) && !served(&c.key) {
                        consumers.insert(Site {
                            module: (*m).to_owned(),
                            line: c.line,
                            caller: owner_at_line(x, m, c.line),
                        });
                    }
                }
            }
            if !consumers.is_empty() {
                out.removed_routes.push(RemovedRoute {
                    key: key.clone(),
                    module: module.to_owned(),
                    consumers: consumers.into_iter().collect(),
                });
            }
        }
        for (c, module, x) in added {
            if !served(&c.key) {
                out.new_unserved.push(NewUnserved {
                    key: c.key.clone(),
                    site: Site {
                        module: module.to_owned(),
                        line: c.line,
                        caller: owner_at_line(x, module, c.line),
                    },
                });
            }
        }
        out.new_unserved.sort_by(|a, b| a.site.cmp(&b.site));
    }

    fn prior(&self) -> &InMemoryGraph {
        let Some(load) = self.inp.prior else {
            return self.inp.current;
        };
        self.prior
            .get_or_init(load)
            .as_ref()
            .unwrap_or(self.inp.current)
    }

    fn compare_file(&self, before: &FileExtract, after: Option<&FileExtract>, out: &mut BaseDiff) {
        let now: HashMap<SymbolId, &Node> = after
            .map(|a| {
                a.defs
                    .iter()
                    .filter(|d| compared(d))
                    .map(|d| (d.id, d))
                    .collect()
            })
            .unwrap_or_default();
        let old_sigs = signatures(before);
        let new_sigs = after.map(signatures).unwrap_or_default();
        let mut seen = HashSet::new();
        for d in before.defs.iter().filter(|d| compared(d)) {
            // several definition sites can share one id (multi-clause functions)
            if !seen.insert(d.id) {
                continue;
            }
            let Some(now_def) = now.get(&d.id) else {
                out.deleted.push(Deleted {
                    def: d.clone(),
                    callers: self.callers_of_deleted(d),
                });
                continue;
            };
            let Some(after) = after else { continue };
            if let (Some(old), Some(new)) = (old_sigs.get(&d.id), new_sigs.get(&d.id)) {
                if old.params != new.params {
                    self.signature_changed(now_def, old, new, out);
                }
            }
            let (was, is) = (calls_of(before, d.id), calls_of(after, d.id));
            if was != is {
                out.calls.push(CallDelta {
                    def: (*now_def).clone(),
                    gained: is.difference(&was).cloned().collect(),
                    lost: was.difference(&is).cloned().collect(),
                });
            }
        }
    }

    /// The extract that describes `module` as the current graph sees it.
    fn refs_of(&self, module: &str) -> Option<&[RefRec]> {
        if let Some(x) = self.fresh.get(module) {
            return Some(&x.refs);
        }
        self.cache
            .get_or_init(self.inp.cache)
            .get(module)
            .map(|c| c.extract.refs.as_slice())
    }

    /// Does a caller in a file the diff touched still name `name`? An untouched
    /// file cannot have dropped its reference, so only a touched one is checked.
    fn still_references(&self, caller: &Node, name: &str, kind: EdgeKind) -> bool {
        if !self.in_diff.contains(caller.module_path.as_str()) {
            return true;
        }
        let Some(x) = self.fresh.get(caller.module_path.as_str()) else {
            return false;
        };
        if kind == EdgeKind::Imports {
            return x.imports.iter().any(|i| i.imported_name == name);
        }
        x.refs.iter().any(|r| {
            r.name == name
                && std::iter::once(caller.span)
                    .chain(caller.extra_spans.iter().copied())
                    .any(|s| within(s, r.site.start_line, r.site.start_col))
        })
    }

    fn callers_of_deleted(&self, def: &Node) -> Vec<Site> {
        let mut sites = BTreeSet::new();
        for e in self.prior().in_edges(def.id) {
            if !matches!(
                e.kind,
                EdgeKind::Calls | EdgeKind::References | EdgeKind::Imports
            ) {
                continue;
            }
            // a caller the diff also removed is not left broken
            let Some(caller) = self.inp.current.get(e.src) else {
                continue;
            };
            if caller.id == def.id || !self.still_references(caller, &def.name, e.kind) {
                continue;
            }
            sites.insert(Site {
                module: caller.module_path.clone(),
                line: e.site.start_line,
                caller: caller.id,
            });
        }
        // an index taken after the deletion has no edge into the symbol, but an
        // import of it left in another file is recorded as dangling (#195)
        for d in self.inp.current.dangling() {
            if d.target_module == def.module_path && d.name == def.name {
                sites.insert(Site {
                    module: d.module_path.clone(),
                    line: d.site.start_line,
                    caller: d.src,
                });
            }
        }
        sites.into_iter().collect()
    }

    fn signature_changed(&self, def: &Node, old: &Signature, new: &Signature, out: &mut BaseDiff) {
        let mut outside = BTreeSet::new();
        for e in self.inp.current.in_edges(def.id) {
            if e.kind != EdgeKind::Calls {
                continue;
            }
            let Some(caller) = self.inp.current.get(e.src) else {
                continue;
            };
            let site = Site {
                module: caller.module_path.clone(),
                line: e.site.start_line,
                caller: caller.id,
            };
            if let Some(args) = self.args_at(&caller.module_path, e.site, &def.name) {
                if old.accepts(args) && !new.accepts(args) {
                    out.arity.push(ArityBreak {
                        def: def.clone(),
                        site: site.clone(),
                        args,
                        old: old.clone(),
                        new: new.clone(),
                    });
                }
            }
            if !self.in_diff.contains(caller.module_path.as_str()) {
                outside.insert(site);
            }
        }
        out.signatures.push(SignatureChange {
            def: def.clone(),
            old: old.clone(),
            new: new.clone(),
            callers_outside: outside.into_iter().collect(),
        });
    }

    /// The argument count of the call to `name` at `site`, if its file's extract
    /// recorded one there.
    fn args_at(&self, module: &str, site: Span, name: &str) -> Option<u32> {
        self.refs_of(module)?
            .iter()
            .find(|r| {
                r.name == name
                    && r.site.start_line == site.start_line
                    && r.site.start_col == site.start_col
            })
            .and_then(|r| r.args)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(src: &str, module: &str) -> FileExtract {
        let registry = lang::registry();
        let adapter = lang::adapter_for(&registry, Path::new(module)).unwrap();
        parse::extract_source(src, adapter, module, &registry, &mut HashMap::new()).unwrap()
    }

    #[test]
    fn a_changed_body_gains_and_loses_calls_by_name() {
        let before = ts("export function f() { a(); b(); }\n", "m.ts");
        let after = ts("export function f() { b(); c(); }\n", "m.ts");
        let f = before.defs.iter().find(|d| d.name == "f").unwrap().id;
        let (was, is) = (calls_of(&before, f), calls_of(&after, f));
        assert_eq!(is.difference(&was).collect::<Vec<_>>(), ["c"]);
        assert_eq!(was.difference(&is).collect::<Vec<_>>(), ["a"]);
    }

    #[test]
    fn signatures_are_recorded_beside_the_defs() {
        let x = ts("export function f(a: number, b?: number) {}\n", "m.ts");
        let f = x.defs.iter().find(|d| d.name == "f").unwrap().id;
        let sig = signatures(&x)[&f];
        assert_eq!((sig.min, sig.max), (1, Some(2)));
        let call = ts("f(1, 2, 3);\n", "n.ts");
        assert_eq!(call.refs[0].args, Some(3));
    }
}
