//! Git overlay (v3): mine the repo's history for evolutionary risk signals —
//! churn, bug-density, ownership — and co-change coupling, then materialize them
//! onto IR nodes (`RiskScores`) and `ChangesWith` edges. Language-agnostic:
//! reads `git log`, not ASTs. See docs/06-risk-and-queries.md.
//!
//! File granularity, so it works for any language and even Tier-0 support.
//! Best-effort: no git / shallow clone → an empty overlay, never an error.

use ir::{Edge, EdgeKind, EdgeSource, Node, RiskScores, Span, SymbolId};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// Only mine this many most-recent commits (keeps big repos bounded).
const COMMIT_WINDOW: usize = 3000;
/// Skip commits touching more files than this (bulk refactors add co-change noise).
const MAX_FILES_PER_COMMIT: usize = 40;
/// Minimum shared commits before a co-change edge is considered.
const MIN_SHARED: u32 = 2;
/// Minimum coupling score to emit a co-change edge.
const MIN_COUPLING: f32 = 0.3;

// Composite risk weights. Public so `eval --risk` can score the blend that actually
// ships rather than a copy of it that drifts.
//
// Fitted rather than chosen, at last (#19). `eval --risk` on the two corpora with
// enough held-out fix history to score — this repo, and a two-root Elixir+TS stack —
// says the file-level git terms do not survive blending:
//
//   weights (churn,bug,own,fanout)   5noobs lift@25%   ripple lift@25%
//   0.4, 0.4, 0.2, 0.4  (was)              0.94×             2.80×
//   0,   0,   0,   1    (now)              1.95×             2.80×
//   0.5, 0,   0,   1                       1.30×             3.20×
//
// Fanout-only is the only vector that beats the old blend on one corpus without
// losing on the other. It is not "drop the git signal": `fanout` is the fusion —
// static dependents ∪ co-change dependents — so history still decides most of it.
// What it drops is churn/bug-density/ownership as *blend inputs*; the terms are
// still mined, still reported by `risk`, and still available via `--weights`,
// because they disagree per repo (churn wins here, ownership wins there) and two
// corpora cannot settle that.
pub const W_CHURN: f32 = 0.0;
pub const W_BUG: f32 = 0.0;
pub const W_OWN: f32 = 0.0;
/// Structural dependents ∪ co-change dependents — the one term that ranked
/// fix-touched files well on every corpus measured.
pub const W_FANOUT: f32 = 1.0;
/// Test coverage: a symbol many tests cover is safer to change, so it *lowers*
/// review priority (the term blended is `1 - test_proximity`).
///
/// Held at 0 by measurement, not by omission (#45). `eval --review` on this repo,
/// SZZ corpus, budget 15, 7 measurable cases:
///
///   W_TEST   mean normalized rank   lift over chance
///   0.0            0.027               18.69×   (fanout-only, ships)
///   0.3            0.030               16.84×
///   1.0            0.030               16.58×
///
/// Every non-zero weight ranked the defective symbol *worse*: "safer because tested"
/// and "defect-prone enough to get fixed" are not the same axis, and blending the
/// first in dilutes the reach signal that actually predicts the fix. The field is
/// still populated and reported by `risk` — a reviewer wants to see coverage — but it
/// stays out of the composite. Same standard as the git terms above: populating is
/// unconditional, weighting needs the number to improve.
pub const W_TEST: f32 = 0.0;

#[derive(Default)]
struct RawMetrics {
    commits: u32,
    fix_commits: u32,
    authors: HashSet<String>,
}

/// Mined, normalized signals keyed by index-root-relative module path.
#[derive(Default, Serialize, Deserialize)]
pub struct GitOverlay {
    pub file_risk: HashMap<String, RiskScores>,
    pub cochange: Vec<(String, String, f32)>,
    /// Commits that touched each file in the mining window. With a pair's score
    /// (shared / the smaller of the two counts) it recovers how often the pair
    /// moved together, which is what a reader needs to judge a missing co-change
    /// (#193).
    #[serde(default)]
    pub commits: HashMap<String, u32>,
}

/// Mine `root`'s git history. Returns an empty overlay if there's no repo.
pub fn mine(root: &Path) -> GitOverlay {
    try_mine(root).unwrap_or_default()
}

/// Is `path` (relative to `root`) tracked in the git index of the repository
/// holding `root`? `false` when there is no repository.
pub fn is_tracked(root: &Path, path: &str) -> bool {
    let Ok(repo) = git2::Repository::discover(root) else {
        return false;
    };
    let (Some(workdir), Ok(index)) = (repo.workdir(), repo.index()) else {
        return false;
    };
    let abs = root
        .canonicalize()
        .unwrap_or_else(|_| root.to_path_buf())
        .join(path);
    let workdir = workdir
        .canonicalize()
        .unwrap_or_else(|_| workdir.to_path_buf());
    let Ok(rel) = abs.strip_prefix(&workdir) else {
        return false;
    };
    index.get_path(rel, 0).is_some()
}

/// How much history `mine` had to work with. Churn, bug-density and ownership are
/// all derived from it, and with too little of it they come out `0.00`, the value
/// for *least risky*, so callers must be able to tell "low" from "unknown" (#124).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct History {
    /// Non-merge commits with a parent reachable from HEAD, capped at the mining
    /// window. These are the only commits `mine` learns from: the root commit is
    /// skipped because diffing it against the empty tree touches every file.
    pub usable_commits: usize,
    /// `git rev-parse --is-shallow-repository`: history was cut off by the clone.
    pub shallow: bool,
}

/// What history `root` has, or `None` when it is not in a git repository or HEAD
/// has no commits.
pub fn history(root: &Path) -> Option<History> {
    let repo = git2::Repository::discover(root).ok()?;
    let mut revwalk = repo.revwalk().ok()?;
    revwalk.push_head().ok()?;
    let mut usable_commits = 0;
    for oid in revwalk.take(COMMIT_WINDOW) {
        let Ok(oid) = oid else { continue };
        let Ok(commit) = repo.find_commit(oid) else {
            continue;
        };
        if commit.parent_count() == 1 {
            usable_commits += 1;
        }
    }
    Some(History {
        usable_commits,
        shallow: repo.is_shallow(),
    })
}

/// Fewer commits than this and the git-derived terms say nothing: one or two
/// commits give every touched file the same churn and no fix to count.
pub const MIN_USABLE_COMMITS: usize = 5;

/// Why the git-derived risk terms of `root` cannot be read as measurements, or
/// `None` when there is enough history for them to mean something.
pub fn history_caveat(history: Option<History>) -> Option<String> {
    let Some(h) = history else {
        return Some("no git history".to_owned());
    };
    if h.usable_commits >= MIN_USABLE_COMMITS {
        return None;
    }
    let shallow = if h.shallow { "shallow clone, " } else { "" };
    Some(format!(
        "{shallow}only {} usable commit(s) of history (need {MIN_USABLE_COMMITS})",
        h.usable_commits
    ))
}

/// The overlay cache: the HEAD it was mined at, plus the overlay itself.
#[derive(Serialize, Deserialize)]
struct CachedOverlay {
    head: String,
    #[serde(flatten)]
    overlay: GitOverlay,
}

/// HEAD commit id, or `None` when there is no repo / no commits.
fn head_sha(root: &Path) -> Option<String> {
    let repo = git2::Repository::discover(root).ok()?;
    let sha = repo.head().ok()?.peel_to_commit().ok()?.id().to_string();
    Some(sha)
}

/// `mine`, but skip it when HEAD has not moved since the last index.
///
/// The overlay is derived entirely from committed history (`git log`), so it can
/// only change when HEAD changes — uncommitted edits never affect churn or
/// co-change. Mining walks the whole history and was the single slowest phase of a
/// warm re-index (≈490ms of 770ms on a 775-file repo); the common agent loop is
/// edit → reindex with HEAD unmoved, so caching it by HEAD sha turns that phase into
/// a file read. The cache lives at `<root>/.ripple/overlay.json`, so it is wiped and
/// rebuilt with the graph, and a HEAD-sha mismatch (any new commit) re-mines.
pub fn mine_cached(root: &Path) -> GitOverlay {
    let Some(head) = head_sha(root) else {
        return GitOverlay::default(); // no repo: nothing to mine or cache
    };
    let cache = root.join(".ripple").join("overlay.json");
    if let Ok(bytes) = std::fs::read(&cache) {
        if let Ok(cached) = serde_json::from_slice::<CachedOverlay>(&bytes) {
            // a cache written before `commits` existed has pairs and no counts;
            // mining again is cheaper than reporting co-changes without them
            let complete = cached.overlay.cochange.is_empty() || !cached.overlay.commits.is_empty();
            if cached.head == head && complete {
                return cached.overlay;
            }
        }
    }
    let cached = CachedOverlay {
        head,
        overlay: mine(root),
    };
    // best-effort persist: a write failure just means the next index re-mines
    if let Ok(bytes) = serde_json::to_vec(&cached) {
        if let Some(dir) = cache.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(&cache, bytes);
    }
    cached.overlay
}

/// Changed line ranges per file (index-root-relative) for a diff. `base = None`
/// diffs the working tree against HEAD ("what you're about to commit"); otherwise
/// against the given rev. Used by `review_focus`.
///
/// A git failure is an error, not an empty map: a misspelled base used to read as
/// "no changes to review", the answer that tells a reviewer to stop looking (#185).
pub fn diff_lines(root: &Path, base: Option<&str>) -> Result<DiffLines, git2::Error> {
    try_diff(root, base)
}

/// What a diff changed, per index-root-relative path, in working-tree line
/// numbers.
#[derive(Debug, Default, Clone)]
pub struct DiffLines {
    /// Line ranges the diff added or rewrote.
    pub added: HashMap<String, Vec<(u32, u32)>>,
    /// Pure deletions: the working-tree line the removed block sat after, and how
    /// many lines it had. Such a hunk has no new line to point at, and dropping it
    /// hid every edit that only removed code (#191). A file deleted outright is
    /// not here: none of its symbols are left to credit.
    pub deleted: HashMap<String, Vec<(u32, u32)>>,
    /// Files the diff deleted outright, sorted. Their symbols are gone, and only a
    /// comparison with the base version can say which ones (#196).
    pub removed: Vec<String>,
}

impl DiffLines {
    /// Did the diff change nothing?
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.deleted.is_empty() && self.removed.is_empty()
    }
}

/// The text of `rel` (index-root-relative) at `base`, or at `HEAD` without one.
/// `Ok(None)` when the file did not exist there or is not UTF-8 text.
pub fn file_at(root: &Path, base: Option<&str>, rel: &str) -> Result<Option<String>, git2::Error> {
    let repo = git2::Repository::discover(root)?;
    let workdir = repo
        .workdir()
        .and_then(|w| w.canonicalize().ok())
        .ok_or_else(|| git2::Error::from_str("no workdir"))?;
    let index_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let prefix = index_root
        .strip_prefix(&workdir)
        .map_err(|_| git2::Error::from_str("index root is outside the repository"))?;
    let tree = match base {
        Some(b) => repo.revparse_single(b)?.peel_to_tree()?,
        None => repo.head()?.peel_to_tree()?,
    };
    let entry = match tree.get_path(&prefix.join(rel)) {
        Ok(e) => e,
        Err(e) if e.code() == git2::ErrorCode::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let blob = entry.to_object(&repo)?.peel_to_blob()?;
    Ok(std::str::from_utf8(blob.content()).ok().map(str::to_owned))
}

/// One held-out commit: what it touched, and whether it looks like a fix.
pub struct TestCommit {
    /// Changed files, index-root-relative.
    pub files: Vec<String>,
    /// Message looks like a fix — the label risk scoring is judged against.
    pub is_fix: bool,
}

/// A train/test split of the repo's history, so co-change can be scored on
/// commits it was never mined from.
#[derive(Default)]
pub struct Holdout {
    /// The held-out commits, newest first.
    pub test: Vec<TestCommit>,
    /// Signals mined strictly from commits *older* than the held-out window.
    pub train: GitOverlay,
    /// How many commits fed `train` (0 = history too short to train on).
    pub train_commits: usize,
}

/// Split `root`'s history at the `k`th most recent eligible commit: those `k`
/// become the test set, everything older is mined into `train`.
///
/// Every commit newer than the split point is withheld from mining, including
/// ones ineligible as test cases (merges, single-file, bulk) — otherwise the
/// co-change score would be measured on commits it learned from, which is
/// exactly the leak this exists to close.
pub fn holdout(root: &Path, k: usize) -> Holdout {
    holdout_at(root, 0, k)
}

/// `holdout`, but skipping the newest `skip` eligible commits first.
///
/// Every "newest k" window contains every smaller one, so comparing k=30 against
/// k=50 compares a window with a subset of itself. `skip` makes two windows genuinely
/// disjoint, which is what fitting on one and grading on the other requires. Skipped
/// commits are excluded from training too — they are newer than the test window.
pub fn holdout_at(root: &Path, skip: usize, k: usize) -> Holdout {
    try_holdout(root, skip, k).unwrap_or_default()
}

fn try_holdout(root: &Path, skip: usize, k: usize) -> Result<Holdout, git2::Error> {
    let repo = git2::Repository::discover(root)?;
    let workdir = repo
        .workdir()
        .and_then(|w| w.canonicalize().ok())
        .ok_or_else(|| git2::Error::from_str("no workdir"))?;
    let index_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let mut revwalk = repo.revwalk()?;
    revwalk.push_head()?;
    revwalk.set_sorting(git2::Sort::TIME)?;

    let mut test = Vec::new();
    let mut acc = Accum::default();
    let mut train_commits = 0usize;
    let mut skipped = 0usize;
    let mut renames = Renames::default();
    for oid in revwalk {
        if train_commits >= COMMIT_WINDOW {
            break;
        }
        let Ok(commit) = repo.find_commit(oid?) else {
            continue;
        };
        if commit.parent_count() != 1 {
            continue; // skip merges and root
        }
        let touched = changed_files(&repo, &commit, &workdir, &index_root);
        let files: Vec<String> = touched.files.iter().map(|f| renames.current(f)).collect();
        for (old, new) in &touched.renames {
            renames.record(old, new);
        }
        let eligible = files.len() >= 2 && files.len() <= MAX_FILES_PER_COMMIT;
        if skipped < skip {
            skipped += usize::from(eligible);
            continue; // newer than the test window: neither tested nor trained on
        }
        if test.len() < k {
            if eligible {
                test.push(TestCommit {
                    is_fix: is_fix(commit.message().unwrap_or("")),
                    files,
                });
            }
            continue; // inside the holdout window: trains nothing
        }
        if files.is_empty() || files.len() > MAX_FILES_PER_COMMIT {
            continue;
        }
        acc.add(&files, is_fix(commit.message().unwrap_or("")), &commit);
        train_commits += 1;
    }
    Ok(Holdout {
        test,
        train: acc.finalize(),
        train_commits,
    })
}

/// One SZZ case: a fix commit, the commit blame says introduced the bug it
/// removed, and the file that bug lived in. Indexing the tree at `introduced_at`
/// and asking `review` where the defective symbol ranks is the review-targeting
/// measurement (#55) — the file-level `eval --risk` cannot see it because it scores
/// across commits, not within one.
pub struct SzzCase {
    /// The fix commit's sha (reporting only).
    pub fix: String,
    /// The commit blame attributes the removed lines to — the tree to index.
    pub introduced_at: String,
    /// The defective file, index-root-relative. The symbol is localised at review
    /// time from this commit's own diff, not by tracking lines across `C..F^`.
    pub file: String,
    /// Days between the introducing commit and the fix — the escape window.
    pub escaped_days: i64,
    /// Share of the fix's removed lines that blame to `introduced_at` (≥ the
    /// threshold, by construction).
    pub convergence: f32,
}

/// The outcome of an SZZ scan: the kept cases plus how many were dropped because
/// their introducer was a bulk commit. The count is reported so a shallow clone
/// whose corpus is eaten by its squashed initial import isn't silently thin — the
/// same no-silent-caps rule the co-change guard already follows.
#[derive(Default)]
pub struct SzzScan {
    pub cases: Vec<SzzCase>,
    /// Cases dropped because the introducing commit touched more than
    /// `max_introducer_files` files — a bulk/initial commit, not a real change.
    pub skipped_bulk: usize,
}

/// Mine an SZZ corpus: for each fix commit in the newest `scan`, blame the lines
/// it removed back to the commit that introduced them, and keep the cases where
/// blame converges on one commit (`min_convergence`) that is old enough to count
/// as an escaped defect (`min_escape_days`). Returns up to `max_cases`, newest fix
/// first. Empty on any git error.
///
/// The removed lines are the pre-fix (F^) version of what the fix rewrote — the
/// bug. Blaming them at F^ names the commit that last touched each, the standard
/// SZZ approximation for "who introduced it". Convergence guards against a fix that
/// rewrites many unrelated lines: a case is only kept when one commit owns the
/// majority of them.
///
/// A case whose introducer touched more than `max_introducer_files` files is
/// dropped: that is a bulk or initial commit (a shallow clone's oldest commit
/// squashes the whole app), and ranking the defective symbol out of its thousand
/// is not the review-targeting question `review` faces in practice. See #67.
pub fn szz_cases(
    root: &Path,
    scan: usize,
    max_cases: usize,
    min_convergence: f32,
    min_escape_days: i64,
    max_introducer_files: usize,
) -> SzzScan {
    try_szz(
        root,
        scan,
        max_cases,
        min_convergence,
        min_escape_days,
        max_introducer_files,
    )
    .unwrap_or_default()
}

/// Lines the fix removed from its parent, keyed by the file's workdir-relative path
/// at the parent (F^) — the coordinates blame expects.
fn removed_lines(
    repo: &git2::Repository,
    parent: &git2::Commit,
    fix: &git2::Commit,
) -> HashMap<std::path::PathBuf, Vec<u32>> {
    let mut map: HashMap<std::path::PathBuf, Vec<u32>> = HashMap::new();
    let (Ok(pt), Ok(ft)) = (parent.tree(), fix.tree()) else {
        return map;
    };
    let Ok(diff) = repo.diff_tree_to_tree(Some(&pt), Some(&ft), None) else {
        return map;
    };
    let _ = diff.foreach(
        &mut |_, _| true,
        None,
        None,
        Some(&mut |delta, _hunk, line| {
            // '-' is a line present in F^ and gone in F: the code the fix rewrote
            if line.origin() == '-' {
                if let (Some(p), Some(l)) = (delta.old_file().path(), line.old_lineno()) {
                    map.entry(p.to_path_buf()).or_default().push(l);
                }
            }
            true
        }),
    );
    map
}

fn try_szz(
    root: &Path,
    scan: usize,
    max_cases: usize,
    min_convergence: f32,
    min_escape_days: i64,
    max_introducer_files: usize,
) -> Result<SzzScan, git2::Error> {
    let repo = git2::Repository::discover(root)?;
    let workdir = repo
        .workdir()
        .and_then(|w| w.canonicalize().ok())
        .ok_or_else(|| git2::Error::from_str("no workdir"))?;
    let index_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let rel = |p: &Path| -> Option<String> {
        let rel = workdir.join(p).strip_prefix(&index_root).ok()?.to_owned();
        Some(rel.to_string_lossy().replace('\\', "/"))
    };

    let mut revwalk = repo.revwalk()?;
    revwalk.push_head()?;
    revwalk.set_sorting(git2::Sort::TIME)?;

    let mut cases = Vec::new();
    let mut skipped_bulk = 0usize;
    for oid in revwalk.take(scan) {
        if cases.len() >= max_cases {
            break;
        }
        let Ok(fix) = repo.find_commit(oid?) else {
            continue;
        };
        if fix.parent_count() != 1 || !is_fix(fix.message().unwrap_or("")) {
            continue;
        }
        let Ok(parent) = fix.parent(0) else { continue };
        let removed = removed_lines(&repo, &parent, &fix);
        if removed.is_empty() {
            continue;
        }

        // blame every removed line at F^, tallying the introducing commit — overall
        // (for convergence) and per file (to pick the defective file)
        let mut per_commit: HashMap<git2::Oid, u32> = HashMap::new();
        let mut per_file: HashMap<(git2::Oid, String), u32> = HashMap::new();
        let mut total = 0u32;
        for (path, lines) in &removed {
            let mut opts = git2::BlameOptions::new();
            opts.newest_commit(parent.id());
            let Ok(blame) = repo.blame_file(path, Some(&mut opts)) else {
                continue;
            };
            let Some(key) = rel(path) else { continue };
            for &l in lines {
                let Some(hunk) = blame.get_line(l as usize) else {
                    continue;
                };
                let c = hunk.final_commit_id();
                *per_commit.entry(c).or_default() += 1;
                *per_file.entry((c, key.clone())).or_default() += 1;
                total += 1;
            }
        }
        if total == 0 {
            continue;
        }

        // the introducing commit: most blamed lines, lowest oid to break ties
        let Some((&c_oid, &c_lines)) = per_commit
            .iter()
            .max_by(|a, b| a.1.cmp(b.1).then_with(|| b.0.cmp(a.0)))
        else {
            continue;
        };
        #[allow(clippy::cast_precision_loss)]
        let convergence = c_lines as f32 / total as f32;
        if convergence < min_convergence || c_oid == fix.id() {
            continue;
        }
        let Ok(introducer) = repo.find_commit(c_oid) else {
            continue;
        };
        if introducer.parent_count() != 1 {
            continue; // need a single-parent commit to diff for the review
        }
        // drop bulk/initial introducers: a squashed import touches thousands of
        // symbols, and ranking the defect out of that isn't the review question (#67)
        if changed_files(&repo, &introducer, &workdir, &index_root)
            .files
            .len()
            > max_introducer_files
        {
            skipped_bulk += 1;
            continue;
        }
        let escaped = (fix.time().seconds() - introducer.time().seconds()) / 86_400;
        if escaped < min_escape_days {
            continue;
        }
        // defective file: the one this introducer owns the most blamed lines in
        let Some(file) = per_file
            .iter()
            .filter(|((oid, _), _)| *oid == c_oid)
            .max_by(|a, b| a.1.cmp(b.1).then_with(|| b.0 .1.cmp(&a.0 .1)))
            .map(|((_, f), _)| f.clone())
        else {
            continue;
        };
        cases.push(SzzCase {
            fix: fix.id().to_string(),
            introduced_at: c_oid.to_string(),
            file,
            escaped_days: escaped,
            convergence,
        });
    }
    Ok(SzzScan {
        cases,
        skipped_bulk,
    })
}

fn try_diff(root: &Path, base: Option<&str>) -> Result<DiffLines, git2::Error> {
    let repo = git2::Repository::discover(root)?;
    let workdir = repo
        .workdir()
        .and_then(|w| w.canonicalize().ok())
        .ok_or_else(|| git2::Error::from_str("no workdir"))?;
    let index_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());

    let old_tree = match base {
        Some(b) => repo.revparse_single(b)?.peel_to_tree()?,
        None => repo.head()?.peel_to_tree()?,
    };
    let mut opts = git2::DiffOptions::new();
    opts.context_lines(0); // hunk ranges = changed lines only, no surrounding context
                           // a brand-new, not-yet-added file is part of the change under review: extracting
                           // code into a new module otherwise reviews as if only the call site moved (#147).
                           // Ignored files stay out, the same as the index walk.
    opts.include_untracked(true)
        .recurse_untracked_dirs(true)
        .show_untracked_content(true);
    let diff = repo.diff_tree_to_workdir_with_index(Some(&old_tree), Some(&mut opts))?;

    let mut out = DiffLines::default();
    diff.foreach(
        &mut |_, _| true,
        None,
        Some(&mut |delta, hunk| {
            if delta.status() == git2::Delta::Deleted {
                // nothing of the file is left to attribute a line to, but which
                // file it was is what the base comparison starts from
                let old = delta.old_file().path().map(|p| workdir.join(p));
                if let Some(rel) = old
                    .as_deref()
                    .and_then(|p| p.strip_prefix(&index_root).ok())
                {
                    out.removed.push(rel.to_string_lossy().replace('\\', "/"));
                }
                return true;
            }
            let Some(p) = delta.new_file().path() else {
                return true;
            };
            let full = workdir.join(p);
            let Ok(rel) = full.strip_prefix(&index_root) else {
                return true;
            };
            let key = rel.to_string_lossy().replace('\\', "/");
            let (start, added) = (hunk.new_start(), hunk.new_lines());
            if added == 0 {
                // git numbers a zero-length new side by the line before the gap
                out.deleted
                    .entry(key)
                    .or_default()
                    .push((start, hunk.old_lines()));
            } else {
                out.added
                    .entry(key)
                    .or_default()
                    .push((start, start + added - 1));
            }
            true
        }),
        None,
    )?;
    out.removed.sort_unstable();
    out.removed.dedup();
    Ok(out)
}

fn try_mine(root: &Path) -> Result<GitOverlay, git2::Error> {
    let repo = git2::Repository::discover(root)?;
    let workdir = repo
        .workdir()
        .and_then(|w| w.canonicalize().ok())
        .ok_or_else(|| git2::Error::from_str("bare repo has no workdir"))?;
    let index_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());

    let mut revwalk = repo.revwalk()?;
    revwalk.push_head()?;
    revwalk.set_sorting(git2::Sort::TIME)?;

    let mut acc = Accum::default();
    let mut renames = Renames::default();

    for oid in revwalk.take(COMMIT_WINDOW) {
        let Ok(oid) = oid else { continue };
        let Ok(commit) = repo.find_commit(oid) else {
            continue;
        };
        if commit.parent_count() != 1 {
            continue; // skip merges (noisy) and the root commit (diffs vs empty tree = all files)
        }
        let touched = changed_files(&repo, &commit, &workdir, &index_root);
        // attribute to the name the file has now, so a rename doesn't orphan its history
        let files: Vec<String> = touched.files.iter().map(|f| renames.current(f)).collect();
        for (old, new) in &touched.renames {
            renames.record(old, new);
        }
        if files.is_empty() || files.len() > MAX_FILES_PER_COMMIT {
            continue;
        }
        acc.add(&files, is_fix(commit.message().unwrap_or("")), &commit);
    }

    Ok(acc.finalize())
}

/// Per-file counters and co-change pair counts, accumulated commit by commit.
#[derive(Default)]
struct Accum {
    raw: HashMap<String, RawMetrics>,
    pair_shared: HashMap<(String, String), u32>,
}

impl Accum {
    fn add(&mut self, files: &[String], is_fix: bool, commit: &git2::Commit) {
        let author = commit.author().name().unwrap_or("?").to_owned();
        for f in files {
            let m = self.raw.entry(f.clone()).or_default();
            m.commits += 1;
            m.fix_commits += u32::from(is_fix);
            m.authors.insert(author.clone());
        }
        // co-change: every unordered pair in this commit
        for i in 0..files.len() {
            for j in (i + 1)..files.len() {
                let (a, b) = order(&files[i], &files[j]);
                *self.pair_shared.entry((a, b)).or_default() += 1;
            }
        }
    }

    fn finalize(self) -> GitOverlay {
        finalize(self.raw, self.pair_shared)
    }
}

/// Normalize raw metrics to [0,1] percentiles and build co-change edges.
fn finalize(
    raw: HashMap<String, RawMetrics>,
    pair_shared: HashMap<(String, String), u32>,
) -> GitOverlay {
    let churn_vals: Vec<f32> = raw.values().map(|m| m.commits as f32).collect();
    let bug_vals: Vec<f32> = raw
        .values()
        .map(|m| ratio(m.fix_commits, m.commits))
        .collect();
    let own_vals: Vec<f32> = raw
        .values()
        .map(|m| 1.0 / m.authors.len().max(1) as f32)
        .collect();

    let mut file_risk = HashMap::with_capacity(raw.len());
    for (path, m) in &raw {
        let churn = percentile(&churn_vals, m.commits as f32);
        let bug_density = percentile(&bug_vals, ratio(m.fix_commits, m.commits));
        let ownership = percentile(&own_vals, 1.0 / m.authors.len().max(1) as f32);
        let composite = blend(&[
            (W_CHURN, churn, informative(&churn_vals)),
            (W_BUG, bug_density, informative(&bug_vals)),
            (W_OWN, ownership, informative(&own_vals)),
        ]);
        file_risk.insert(
            path.clone(),
            RiskScores {
                churn,
                bug_density,
                ownership,
                composite,
                ..Default::default()
            },
        );
    }

    let commit_count = |p: &str| raw.get(p).map_or(0, |m| m.commits);
    let mut cochange = Vec::new();
    for ((a, b), shared) in pair_shared {
        if shared < MIN_SHARED {
            continue;
        }
        let denom = commit_count(&a).min(commit_count(&b)).max(1) as f32;
        let score = shared as f32 / denom;
        if score >= MIN_COUPLING {
            cochange.push((a, b, score.min(1.0)));
        }
    }
    // deterministic order (pair_shared is a HashMap)
    cochange.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    let commits = raw.iter().map(|(p, m)| (p.clone(), m.commits)).collect();

    GitOverlay {
        file_risk,
        cochange,
        commits,
    }
}

/// Write mined signals onto the graph: set each node's risk from its file, and
/// add symmetric `ChangesWith` edges between module nodes. Returns the number of
/// co-change pairs actually applied (both files present in the graph) — this can
/// be far below `overlay.cochange.len()` when indexed files live in a different
/// git repo than the one mined (e.g. a nested frontend repo).
pub fn apply(overlay: &GitOverlay, nodes: &mut [Node], edges: &mut Vec<Edge>) -> usize {
    for node in nodes.iter_mut() {
        if let Some(r) = overlay.file_risk.get(&node.module_path) {
            node.risk = *r;
        }
    }
    let indexed: HashSet<&str> = nodes.iter().map(|n| n.module_path.as_str()).collect();
    let zero = Span {
        start_line: 0,
        start_col: 0,
        end_line: 0,
        end_col: 0,
    };
    let mut applied = 0;
    for (a, b, score) in &overlay.cochange {
        if !indexed.contains(a.as_str()) || !indexed.contains(b.as_str()) {
            continue;
        }
        let (ma, mb) = (SymbolId::module(a), SymbolId::module(b));
        edges.push(edge(ma, mb, *score, zero));
        edges.push(edge(mb, ma, *score, zero));
        applied += 1;
    }
    applied
}

fn edge(src: SymbolId, dst: SymbolId, score: f32, site: Span) -> Edge {
    Edge {
        src,
        dst,
        kind: EdgeKind::ChangesWith,
        confidence: score,
        site,
        source: EdgeSource::CoChange,
    }
}

/// What one commit touched, and any renames it made.
struct Touched {
    files: Vec<String>,
    /// `(path before, path after)` for each rename in this commit.
    renames: Vec<(String, String)>,
}

fn changed_files(
    repo: &git2::Repository,
    commit: &git2::Commit,
    workdir: &Path,
    index_root: &Path,
) -> Touched {
    let empty = Touched {
        files: Vec::new(),
        renames: Vec::new(),
    };
    let Ok(tree) = commit.tree() else {
        return empty;
    };
    let parent_tree = commit.parent(0).ok().and_then(|p| p.tree().ok());
    let Ok(mut diff) = repo.diff_tree_to_tree(parent_tree.as_ref(), Some(&tree), None) else {
        return empty;
    };
    // ask git to pair up deletes and adds: without this a rename looks like a file
    // appearing with no history, which is exactly how history got orphaned
    let _ = diff.find_similar(Some(git2::DiffFindOptions::new().renames(true)));

    let rel = |p: Option<&Path>| -> Option<String> {
        let p = p?;
        // git path is workdir-relative; re-key to index-root-relative
        let rel = workdir.join(p).strip_prefix(index_root).ok()?.to_owned();
        Some(rel.to_string_lossy().replace('\\', "/"))
    };

    let mut files = Vec::new();
    let mut renames = Vec::new();
    for delta in diff.deltas() {
        if let Some(new) = rel(delta.new_file().path()) {
            files.push(new.clone());
            if delta.status() == git2::Delta::Renamed {
                if let Some(old) = rel(delta.old_file().path()) {
                    renames.push((old, new));
                }
            }
        }
    }
    Touched { files, renames }
}

/// Follows a chain of renames to the name a file has *now*.
///
/// Identity is (path, qualified name), so a rename mints new `SymbolId`s and the old
/// path's history — churn, bug-density, co-change — stops counting toward the file that
/// inherited it. The risk score then drops for a file that was just heavily edited,
/// which is precisely backwards.
///
/// The walk is newest-commit-first, so when a commit renames A → B, every *older*
/// commit's A means today's B. Recording that as it is seen keeps the mapping to one
/// lookup per path.
#[derive(Default)]
struct Renames {
    to_current: HashMap<String, String>,
}

impl Renames {
    /// The current name for a path seen in a commit.
    fn current(&self, path: &str) -> String {
        let mut at = path;
        // a file renamed repeatedly chains; the cap is a cycle guard, not a limit on
        // real history (git cannot produce a cycle, a corrupt map could)
        for _ in 0..16 {
            match self.to_current.get(at) {
                Some(next) if next != at => at = next,
                _ => break,
            }
        }
        at.to_owned()
    }

    /// Record a rename seen in a commit, resolved to today's name.
    fn record(&mut self, old: &str, new: &str) {
        let current = self.current(new);
        if current != old {
            self.to_current.insert(old.to_owned(), current);
        }
    }
}

fn is_fix(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    ["fix", "bug", "revert", "hotfix", "patch", "regression"]
        .iter()
        .any(|kw| m.contains(kw))
}

fn ratio(num: u32, den: u32) -> f32 {
    if den == 0 {
        0.0
    } else {
        num as f32 / den as f32
    }
}

fn order(a: &str, b: &str) -> (String, String) {
    if a <= b {
        (a.to_owned(), b.to_owned())
    } else {
        (b.to_owned(), a.to_owned())
    }
}

/// Percentile rank in [0,1], mapping the minimum value to 0. Uses `count(x < v)`
/// (not `<=`) so files at the low end — e.g. the many files with `bug_density = 0`
/// — score 0, not the fraction-of-ties. `<=` inflated every zero-bug file.
/// Does this signal distinguish anything? A metric with the same value everywhere
/// ranks nothing.
fn informative(values: &[f32]) -> bool {
    let mut it = values.iter();
    let Some(first) = it.next() else { return false };
    it.any(|v| (v - first).abs() > f32::EPSILON)
}

/// Weighted mean over the terms that carry signal, renormalized so the excluded
/// ones don't scale the result down.
///
/// Without this, a metric that is constant across the corpus silently caps the
/// composite: on a single-author repo every file has one author, so `ownership`
/// percentile-ranks to 0 everywhere and its 0.2 weight subtracted a flat 20% from
/// every score. A repo with no `Tests` edges drops `test_proximity` by the same
/// rule, rather than scoring every symbol as untested.
///
/// `complexity` is not one of these terms at all: nothing populates it yet, so it
/// is absent from the blend rather than entering as a measured zero.
fn blend(terms: &[(f32, f32, bool)]) -> f32 {
    let (sum, weight) = terms
        .iter()
        .filter(|(.., informative)| *informative)
        .fold((0.0, 0.0), |(s, w), (weight, value, _)| {
            (s + weight * value, w + weight)
        });
    if weight == 0.0 {
        return 0.0;
    }
    sum / weight
}

/// Second risk pass, once every edge exists: how many things depend on each
/// symbol. Must run after cross-service linking — those edges are exactly the
/// dependents a purely local pass would miss.
///
/// Returns how many nodes got a non-zero fanout.
pub fn score_structure(nodes: &mut [Node], edges: &[Edge]) -> usize {
    // A test is not a dependent in the sense fanout means. Fanout asks "how much
    // breaks if this changes"; a test breaking is how you find out, not damage. Left
    // in, it ranked a well-tested symbol as riskier than an untested one — backwards.
    // Language-blind: a test is whatever has an outgoing Tests edge (#42).
    let tests: HashSet<SymbolId> = edges
        .iter()
        .filter(|e| e.kind == EdgeKind::Tests)
        .map(|e| e.src)
        .collect();

    let mut dependents: HashMap<SymbolId, HashSet<SymbolId>> = HashMap::new();
    for e in edges {
        if tests.contains(&e.src) {
            continue;
        }
        dependents.entry(e.dst).or_default().insert(e.src);
    }
    let counts: Vec<f32> = nodes
        .iter()
        .map(|n| dependents.get(&n.id).map_or(0, HashSet::len) as f32)
        .collect();

    // Test proximity: how many tests cover each symbol (incoming `Tests` edges). A
    // well-tested symbol is safer to change, so this later blends as `1 - percentile`
    // to *lower* its risk. Graded rather than binary — three tests cover more than
    // one — and percentile-ranked within the corpus like every other term (#45).
    let tested_counts: Vec<f32> = {
        let mut by_dst: HashMap<SymbolId, u32> = HashMap::new();
        for e in edges.iter().filter(|e| e.kind == EdgeKind::Tests) {
            *by_dst.entry(e.dst).or_default() += 1;
        }
        nodes
            .iter()
            .map(|n| by_dst.get(&n.id).copied().unwrap_or(0) as f32)
            .collect()
    };

    // whether a term carries signal is a property of the corpus, not of one node:
    // a percentile of 0.0 is a real measurement for the least-changed file, and
    // must not be mistaken for "this metric is missing"
    let (fanout_varies, churn_varies, bug_varies, own_varies) = {
        let column =
            |f: fn(&RiskScores) -> f32| -> Vec<f32> { nodes.iter().map(|n| f(&n.risk)).collect() };
        (
            informative(&counts),
            informative(&column(|r| r.churn)),
            informative(&column(|r| r.bug_density)),
            informative(&column(|r| r.ownership)),
        )
    };
    // percentile-ranked test proximity, and whether the corpus has any tests at all
    let tested_pcts: Vec<f32> = tested_counts
        .iter()
        .map(|c| percentile(&tested_counts, *c))
        .collect();
    let test_varies = informative(&tested_pcts);

    let mut scored = 0;
    for ((node, count), tested_pct) in nodes.iter_mut().zip(&counts).zip(&tested_pcts) {
        node.risk.fanout = percentile(&counts, *count);
        node.risk.test_proximity = *tested_pct;
        if *count > 0.0 {
            scored += 1;
        }
        let r = node.risk;
        node.risk.composite = blend(&[
            (W_CHURN, r.churn, churn_varies),
            (W_BUG, r.bug_density, bug_varies),
            (W_OWN, r.ownership, own_varies),
            (W_FANOUT, r.fanout, fanout_varies),
            // safer-when-tested: higher proximity → lower risk
            (W_TEST, 1.0 - r.test_proximity, test_varies),
        ]);
    }
    scored
}

fn percentile(values: &[f32], v: f32) -> f32 {
    if values.is_empty() {
        return 0.0;
    }
    let lt = values.iter().filter(|&&x| x < v).count();
    lt as f32 / values.len() as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fix_detection() {
        assert!(is_fix("fix: null deref"));
        assert!(is_fix("Revert broken change"));
        assert!(!is_fix("add feature"));
    }

    #[test]
    fn blend_ignores_terms_that_rank_nothing() {
        // a signal identical everywhere carries no information: excluding it must
        // not scale the score down (single-author repos capped composite at 0.8)
        assert!(!informative(&[0.0, 0.0, 0.0]));
        assert!(!informative(&[]));
        assert!(informative(&[0.0, 0.5]));

        let both = blend(&[(0.4, 1.0, true), (0.2, 0.0, true)]);
        assert!((both - 0.666).abs() < 0.01, "got {both}");
        // same values, but the flat term drops out entirely
        let one = blend(&[(0.4, 1.0, true), (0.2, 0.0, false)]);
        assert!((one - 1.0).abs() < f32::EPSILON, "got {one}");
        assert_eq!(blend(&[(0.4, 1.0, false)]), 0.0, "nothing informative");
    }

    #[test]
    fn structure_pass_scores_dependents_and_reblends() {
        let mut nodes = vec![
            module_node("hub.ts"),
            module_node("leaf.ts"),
            module_node("caller_a.ts"),
            module_node("caller_b.ts"),
        ];
        let (hub, leaf) = (nodes[0].id, nodes[1].id);
        let (a, b) = (nodes[2].id, nodes[3].id);
        let e = |src, dst| Edge {
            src,
            dst,
            kind: EdgeKind::Calls,
            confidence: 1.0,
            site: Span {
                start_line: 1,
                start_col: 1,
                end_line: 1,
                end_col: 1,
            },
            source: EdgeSource::Extracted,
        };
        // two distinct dependents on hub, none on leaf; a duplicate edge must not
        // count twice
        let edges = vec![e(a, hub), e(b, hub), e(a, hub)];

        let scored = overlay_score(&mut nodes, &edges);
        assert_eq!(scored, 1, "only hub has dependents");

        let of = |id: SymbolId| nodes.iter().find(|n| n.id == id).expect("node").risk;
        assert!(of(hub).fanout > of(leaf).fanout, "hub must outrank leaf");
        assert_eq!(of(leaf).fanout, 0.0);
        // with no git signal at all, composite is carried entirely by fanout —
        // previously it would have been 0 for every node
        assert!(of(hub).composite > 0.0, "structural risk alone must score");
        assert_eq!(of(leaf).composite, 0.0);
    }

    fn overlay_score(nodes: &mut [Node], edges: &[Edge]) -> usize {
        score_structure(nodes, edges)
    }

    /// Fanout answers "how much breaks if this changes". A test breaking is how
    /// you find out, so counting tests as dependents ranked a well-tested symbol
    /// above an untested one — backwards (#42).
    #[test]
    fn a_test_caller_is_not_a_dependent() {
        let mut nodes = vec![
            module_node("tested.ts"),
            module_node("untested.ts"),
            module_node("caller.ts"),
            module_node("spec.ts"),
        ];
        let (tested, untested) = (nodes[0].id, nodes[1].id);
        let (caller, spec) = (nodes[2].id, nodes[3].id);
        let e = |src, dst, kind| Edge {
            src,
            dst,
            kind,
            confidence: 1.0,
            site: Span {
                start_line: 1,
                start_col: 1,
                end_line: 1,
                end_col: 1,
            },
            source: EdgeSource::Extracted,
        };
        // each symbol has exactly one caller; only one of the callers is a test
        let edges = vec![
            e(caller, untested, EdgeKind::Calls),
            e(spec, tested, EdgeKind::Calls),
            e(spec, tested, EdgeKind::Tests),
        ];

        let scored = overlay_score(&mut nodes, &edges);
        assert_eq!(scored, 1, "only the production caller counts");

        let of = |id: SymbolId| nodes.iter().find(|n| n.id == id).expect("node").risk;
        assert_eq!(of(tested).fanout, 0.0, "its only caller is its test");
        assert!(
            of(untested).fanout > of(tested).fanout,
            "a real dependent still outranks a test one"
        );
        // the same Tests edge populates test_proximity — the field is real now, not a
        // documented 0.0 (#45). The tested symbol ranks above the untested ones.
        assert!(
            of(tested).test_proximity > of(untested).test_proximity,
            "a covered symbol has higher test proximity"
        );
        assert_eq!(of(untested).test_proximity, 0.0, "nothing tests it");
    }

    #[test]
    fn percentile_rank() {
        // count(x < v)/n → minimum maps to 0 (fixes bug-density inflation)
        let vals = vec![1.0, 2.0, 3.0, 4.0];
        assert_eq!(percentile(&vals, 1.0), 0.0); // minimum → 0
        assert_eq!(percentile(&vals, 4.0), 0.75); // 3 of 4 are smaller
                                                  // the acute case: most files have bug_density 0 → they score 0, not the tie fraction
        let bug = vec![0.0, 0.0, 0.0, 0.5];
        assert_eq!(percentile(&bug, 0.0), 0.0);
        assert_eq!(percentile(&[], 5.0), 0.0);
    }

    fn module_node(path: &str) -> Node {
        Node {
            id: SymbolId::module(path),
            kind: ir::NodeKind::Module,
            name: path.to_owned(),
            qualified_name: path.to_owned(),
            module_path: path.to_owned(),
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
            risk: RiskScores::default(),
            doc: None,
            route_path: None,
        }
    }

    /// Commit `files` (each written with fresh content) on top of HEAD.
    fn commit(repo: &git2::Repository, n: u32, files: &[&str]) {
        let workdir = repo.workdir().expect("workdir").to_path_buf();
        let mut index = repo.index().expect("index");
        for f in files {
            std::fs::write(workdir.join(f), format!("v{n}\n")).expect("write");
            index.add_path(Path::new(f)).expect("add");
        }
        index.write().expect("write index");
        let tree = repo
            .find_tree(index.write_tree().expect("write_tree"))
            .expect("tree");
        // explicit, increasing timestamps: commits made in the same second sort
        // arbitrarily under Sort::TIME, which would make the split point random
        let sig = git2::Signature::new(
            "t",
            "t@e",
            &git2::Time::new(1_700_000_000 + i64::from(n) * 60, 0),
        )
        .expect("sig");
        let parents = repo
            .head()
            .ok()
            .and_then(|h| h.peel_to_commit().ok())
            .map(|c| vec![c])
            .unwrap_or_default();
        repo.commit(
            Some("HEAD"),
            &sig,
            &sig,
            &format!("c{n}"),
            &tree,
            &parents.iter().collect::<Vec<_>>(),
        )
        .expect("commit");
    }

    #[test]
    fn diff_includes_untracked_files_but_not_ignored_ones() {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(dir.path()).unwrap();
        commit(&repo, 0, &["a.ts"]);
        // written after `commit`, which would overwrite it with filler content
        std::fs::write(dir.path().join(".gitignore"), "out/\n").unwrap();
        std::fs::write(dir.path().join("new.ts"), "one\ntwo\n").unwrap();
        std::fs::create_dir(dir.path().join("out")).unwrap();
        std::fs::write(dir.path().join("out/bundle.js"), "x\n").unwrap();

        let changed = diff_lines(dir.path(), None).unwrap();
        assert_eq!(changed.added.get("new.ts"), Some(&vec![(1, 2)]));
        assert!(!changed.added.contains_key("out/bundle.js"), "{changed:?}");
    }

    #[test]
    fn a_base_that_does_not_exist_is_an_error_not_an_empty_diff() {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(dir.path()).unwrap();
        commit(&repo, 0, &["a.ts"]);
        let err = diff_lines(dir.path(), Some("no-such-rev")).unwrap_err();
        assert!(err.message().contains("no-such-rev"), "{err}");
        assert!(diff_lines(dir.path(), None).unwrap().is_empty());
    }

    /// A hunk that only removes lines used to be skipped, so deleting code from a
    /// function was invisible to `review` (#191).
    #[test]
    fn a_pure_deletion_is_recorded_at_the_line_it_follows() {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(dir.path()).unwrap();
        commit(&repo, 0, &["a.ts"]);
        let path = dir.path().join("a.ts");
        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("a.ts")).unwrap();
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let sig = git2::Signature::now("t", "t@e").unwrap();
        let head = repo.head().unwrap().peel_to_commit().unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "three lines", &tree, &[&head])
            .unwrap();
        std::fs::write(&path, "one\nthree\n").unwrap();

        let changed = diff_lines(dir.path(), None).unwrap();
        assert!(changed.added.is_empty(), "{changed:?}");
        assert_eq!(changed.deleted.get("a.ts"), Some(&vec![(1, 1)]));
    }

    /// The base comparison reads a file as `HEAD` has it, and learns of files the
    /// working tree deleted outright (#196).
    #[test]
    fn file_at_reads_the_base_and_a_deleted_file_is_listed() {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(dir.path()).unwrap();
        commit(&repo, 0, &["a.ts", "b.ts"]);
        std::fs::write(dir.path().join("a.ts"), "edited\n").unwrap();
        std::fs::remove_file(dir.path().join("b.ts")).unwrap();

        assert_eq!(
            file_at(dir.path(), None, "a.ts").unwrap().as_deref(),
            Some("v0\n"),
            "the base, not the working tree"
        );
        assert_eq!(file_at(dir.path(), None, "nope.ts").unwrap(), None);
        let changed = diff_lines(dir.path(), None).unwrap();
        assert_eq!(changed.removed, ["b.ts"]);
    }

    #[test]
    fn history_caveat_separates_unknown_from_low() {
        let dir = tempfile::tempdir().unwrap();
        assert!(history(dir.path()).is_none(), "not a repo");
        assert_eq!(history_caveat(None).as_deref(), Some("no git history"));

        let repo = git2::Repository::init(dir.path()).unwrap();
        commit(&repo, 0, &["a.txt"]);
        let one = history(dir.path()).expect("repo with HEAD");
        assert_eq!(
            one.usable_commits, 0,
            "the root commit teaches mine nothing"
        );
        assert!(history_caveat(Some(one)).is_some());

        for n in 1..=MIN_USABLE_COMMITS as u32 {
            commit(&repo, n, &["a.txt"]);
        }
        let enough = history(dir.path()).expect("history");
        assert_eq!(enough.usable_commits, MIN_USABLE_COMMITS);
        assert!(history_caveat(Some(enough)).is_none());
    }

    /// Write `content` to `path` and commit it at a fixed day offset, so escape
    /// gaps in the SZZ tests are exact rather than dependent on wall-clock.
    fn commit_at(
        repo: &git2::Repository,
        day: i64,
        msg: &str,
        path: &str,
        content: &str,
    ) -> git2::Oid {
        let workdir = repo.workdir().expect("workdir").to_path_buf();
        std::fs::write(workdir.join(path), content).expect("write");
        let mut index = repo.index().expect("index");
        index.add_path(Path::new(path)).expect("add");
        index.write().expect("write index");
        let tree = repo
            .find_tree(index.write_tree().expect("write_tree"))
            .expect("tree");
        let sig = git2::Signature::new(
            "t",
            "t@e",
            &git2::Time::new(1_700_000_000 + day * 86_400, 0),
        )
        .expect("sig");
        let parents = repo
            .head()
            .ok()
            .and_then(|h| h.peel_to_commit().ok())
            .map(|c| vec![c])
            .unwrap_or_default();
        repo.commit(
            Some("HEAD"),
            &sig,
            &sig,
            msg,
            &tree,
            &parents.iter().collect::<Vec<_>>(),
        )
        .expect("commit")
    }

    #[test]
    fn szz_blames_the_introducer_and_honours_the_escape_gap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = git2::Repository::init(dir.path()).expect("init");
        commit_at(&repo, 0, "seed", "mod.ts", "fn a() {\n  ok();\n}\n");
        // the introducing commit: rewrites line 2 into the bug
        let introducer = commit_at(&repo, 1, "add call", "mod.ts", "fn a() {\n  buggy();\n}\n");
        // the fix, nine days later, rewrites the same line
        commit_at(
            &repo,
            10,
            "fix: wrong call",
            "mod.ts",
            "fn a() {\n  fixed();\n}\n",
        );

        let scan = szz_cases(dir.path(), 10, 10, 0.5, 0, 40);
        assert_eq!(scan.cases.len(), 1, "one converged fix→introducer pair");
        let c = &scan.cases[0];
        assert_eq!(
            c.introduced_at,
            introducer.to_string(),
            "line 2 blames to the introducer, not the seed"
        );
        assert_eq!(c.file, "mod.ts");
        assert_eq!(c.escaped_days, 9);
        assert!((c.convergence - 1.0).abs() < f32::EPSILON);

        // the same corpus with a longer escape requirement keeps nothing
        assert!(
            szz_cases(dir.path(), 10, 10, 0.5, 30, 40).cases.is_empty(),
            "a 9-day escape is below a 30-day floor"
        );

        // the introducer touched one file; a max of 0 makes it bulk and drops the
        // case, counting it — the #67 guard against squashed initial commits
        let bulk = szz_cases(dir.path(), 10, 10, 0.5, 0, 0);
        assert!(
            bulk.cases.is_empty(),
            "introducer over the file cap is dropped"
        );
        assert_eq!(bulk.skipped_bulk, 1, "the drop is counted, not silent");
    }

    #[test]
    fn holdout_trains_only_on_commits_older_than_the_test_window() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = git2::Repository::init(dir.path()).expect("init");
        commit(&repo, 0, &["seed.ts"]); // root commit: no parent, never eligible
        for n in 1..=3 {
            commit(&repo, n, &["a.ts", "b.ts"]); // training-window coupling
        }
        for n in 4..=5 {
            commit(&repo, n, &["c.ts", "d.ts"]); // inside the holdout window
        }

        let split = holdout(dir.path(), 2);
        assert_eq!(split.test.len(), 2, "the two newest eligible commits");
        assert!(split
            .test
            .iter()
            .all(|c| c.files.contains(&"c.ts".to_owned())));
        assert_eq!(split.train_commits, 3);

        let pairs: Vec<(&str, &str)> = split
            .train
            .cochange
            .iter()
            .map(|(a, b, _)| (a.as_str(), b.as_str()))
            .collect();
        assert_eq!(
            pairs,
            vec![("a.ts", "b.ts")],
            "c.ts/d.ts is what the test set is scored on — mining it is the leak"
        );
    }

    /// Rename `from` to `to` and commit it, so git can pair the delete with the add.
    fn rename(repo: &git2::Repository, n: u32, from: &str, to: &str) {
        let workdir = repo.workdir().expect("workdir").to_path_buf();
        std::fs::rename(workdir.join(from), workdir.join(to)).expect("rename");
        let mut index = repo.index().expect("index");
        index.remove_path(Path::new(from)).expect("remove");
        index.add_path(Path::new(to)).expect("add");
        index.write().expect("write index");
        let tree = repo
            .find_tree(index.write_tree().expect("write_tree"))
            .expect("tree");
        let sig = git2::Signature::new(
            "t",
            "t@e",
            &git2::Time::new(1_700_000_000 + i64::from(n) * 60, 0),
        )
        .expect("sig");
        let parent = repo
            .head()
            .ok()
            .and_then(|h| h.peel_to_commit().ok())
            .expect("parent");
        repo.commit(
            Some("HEAD"),
            &sig,
            &sig,
            &format!("rename {from} -> {to}"),
            &tree,
            &[&parent],
        )
        .expect("commit");
    }

    /// A rename must not orphan a file's history. Identity is (path, qualified name), so
    /// a renamed file mints new `SymbolId`s — if the mining stopped counting the old
    /// path, churn and co-change would reset and the risk score would *drop* for a file
    /// that was just heavily edited.
    #[test]
    fn a_rename_keeps_the_history_it_inherited() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = git2::Repository::init(dir.path()).expect("init");
        commit(&repo, 0, &["old.ts", "friend.ts"]);
        for n in 1..=3 {
            commit(&repo, n, &["old.ts", "friend.ts"]); // history under the old name
        }
        rename(&repo, 4, "old.ts", "new.ts");
        commit(&repo, 5, &["new.ts", "friend.ts"]);

        let overlay = mine(dir.path());
        assert!(
            !overlay.file_risk.contains_key("old.ts"),
            "the old name is not a file that exists; its history belongs to the new one"
        );
        let new = overlay
            .file_risk
            .get("new.ts")
            .expect("the renamed file carries risk");
        let friend = overlay.file_risk.get("friend.ts").expect("its co-editor");
        // `new.ts` inherits four commits from `old.ts`, plus the rename and one after,
        // so it outranks its co-editor. Lose the inheritance and the order flips: two
        // commits against five, and the file that was just heavily edited ranks lowest.
        assert!(
            new.churn > friend.churn,
            "the renamed file must keep the churn it inherited: {} vs {}",
            new.churn,
            friend.churn
        );
        // the pair co-changed under both names, which only holds if they were counted
        // as one file
        assert!(
            overlay
                .cochange
                .iter()
                .any(|(a, b, _)| (a == "friend.ts" && b == "new.ts")
                    || (a == "new.ts" && b == "friend.ts")),
            "co-change survives the rename: {:?}",
            overlay.cochange
        );
    }

    #[test]
    fn skip_makes_two_windows_disjoint() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = git2::Repository::init(dir.path()).expect("init");
        commit(&repo, 0, &["seed.ts"]);
        for n in 1..=6 {
            commit(
                &repo,
                n,
                &[if n % 2 == 0 { "even.ts" } else { "odd.ts" }, "shared.ts"],
            );
        }

        // every "newest k" window contains the smaller ones, so a fit graded against
        // one of its own subsets grades itself
        let newest = holdout_at(dir.path(), 0, 2);
        let older = holdout_at(dir.path(), 2, 2);
        assert_eq!(newest.test.len(), 2);
        assert_eq!(older.test.len(), 2);
        // c6,c5 vs c4,c3 — the parity of the non-shared file tells them apart
        assert!(newest.test[0].files.contains(&"even.ts".to_owned()));
        assert!(older.test[0].files.contains(&"even.ts".to_owned()));
        assert_eq!(
            older.train_commits, 2,
            "the skipped commits train nothing either — they are newer than the test window"
        );
    }

    #[test]
    fn holdout_reports_an_empty_training_window() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = git2::Repository::init(dir.path()).expect("init");
        commit(&repo, 0, &["a.ts"]);
        commit(&repo, 1, &["a.ts", "b.ts"]);

        // asking for more test commits than exist leaves nothing to train on;
        // callers need to tell that apart from a real 0%
        let split = holdout(dir.path(), 50);
        assert_eq!(split.test.len(), 1);
        assert_eq!(split.train_commits, 0);
        assert!(split.train.cochange.is_empty());
    }

    #[test]
    fn apply_sets_risk_and_filters_cochange() {
        let mut overlay = GitOverlay::default();
        overlay.file_risk.insert(
            "a.ts".into(),
            RiskScores {
                composite: 0.9,
                churn: 0.9,
                ..Default::default()
            },
        );
        // one pair fully in graph, one pointing at an unindexed file
        overlay.cochange.push(("a.ts".into(), "b.ts".into(), 0.7));
        overlay
            .cochange
            .push(("a.ts".into(), "external.ex".into(), 0.8));

        let mut nodes = vec![module_node("a.ts"), module_node("b.ts")];
        let mut edges = Vec::new();
        let applied = apply(&overlay, &mut nodes, &mut edges);

        // risk materialized onto the matching node
        let a = nodes.iter().find(|n| n.module_path == "a.ts").unwrap();
        assert!((a.risk.composite - 0.9).abs() < 1e-6);
        // only the in-graph pair applied (external.ex dropped), symmetric = 2 edges
        assert_eq!(applied, 1);
        assert_eq!(edges.len(), 2);
        assert!(edges.iter().all(|e| e.kind == EdgeKind::ChangesWith));
    }

    /// The overlay cache reuses a mine only while HEAD is unmoved, and re-mines the
    /// moment a new commit lands — the correctness the warm-index speedup rests on.
    #[test]
    fn overlay_cache_reuses_until_head_moves() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = git2::Repository::init(dir.path()).expect("init");
        commit(&repo, 0, &["seed.ts"]);
        for n in 1..=3 {
            commit(&repo, n, &["a.ts", "b.ts"]);
        }
        let cache = dir.path().join(".ripple").join("overlay.json");

        // first call mines and writes the cache at the current HEAD
        let first = mine_cached(dir.path());
        assert!(!first.cochange.is_empty(), "a.ts/b.ts co-change was mined");
        let head1 = head_sha(dir.path()).unwrap();
        let read_head = |p: &std::path::Path| {
            let v: serde_json::Value = serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap();
            v["head"].as_str().unwrap().to_owned()
        };
        assert_eq!(read_head(&cache), head1, "cache stamped with HEAD");

        // second call: HEAD unmoved → cache hit, same result, cache untouched
        let cached = mine_cached(dir.path());
        assert_eq!(cached.cochange.len(), first.cochange.len());
        assert_eq!(read_head(&cache), head1);

        // a new commit moves HEAD → the cache is stale and must be rewritten
        commit(&repo, 4, &["a.ts", "b.ts"]);
        let head2 = head_sha(dir.path()).unwrap();
        assert_ne!(head1, head2);
        let _ = mine_cached(dir.path());
        assert_eq!(
            read_head(&cache),
            head2,
            "re-mined and re-stamped at new HEAD"
        );
    }
}
