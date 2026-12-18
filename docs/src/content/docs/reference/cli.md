---
title: "CLI reference"
description: "Every ripple command and flag, with what each one is actually for"
sidebar:
  label: "CLI"
  order: 1
---

```
ripple parse <file> [--json]
ripple index <path>... [--calls lsp [--calls-budget 120s]]
ripple neighbors <symbol> [--in|--out] [--depth N] [--in-file <substr>] [--root <path>] [--json]
ripple locate [--] <task words...> [--budget N] [--root <path>] [--json]
ripple search [--] <words...> [--budget N] [--root <path>] [--json]
ripple impact <symbol>... [--budget N] [--in-file <substr>] [--root <path>] [--json] [--verify lsp]
ripple review [<base>] [--budget N] [--root <path>] [--json] [--verify lsp]
ripple path <from> <to> [--depth 6] [--limit 3] [--root <path>] [--json]
ripple risk <symbol|file> [--root <path>] [--json]
ripple mcp [--root <path>]
ripple daemon [run] [--max-resident 8]
ripple daemon register <path> | status | stop
ripple eval [--commits N] [--skip N] [--weights <spec>] [--root <path>]
ripple eval --risk | --review | --vs-grep | --oracle lsp [--sample N] [--granularity function|file]
ripple lsp doctor [--root <path>] [--budget 10s] [--json]
ripple lsp trust [--root <path>]
ripple --help
ripple --version
```

Flags shared by nearly every command:

| Flag | Meaning |
|---|---|
| `--root <path>` | Which repository to answer about. Defaults to `.`; the graph is read from `<root>/.ripple/graph.redb` |
| `--json` | Machine-readable output. Use this for anything scripted — the human format is not a stable interface |
| `--budget N` | Cap the number of hits. The output always reports `{shown, total}` so a cut is visible |
| `--help`, `-h` | Print this usage and exit, from any position — `ripple index --help` answers rather than indexing |
| `--version`, `-V` | Print the version. Worth quoting in a bug report |

An undocumented flag is an error, not a default. `ripple impact f --jsonn` fails with
`unknown flag: --jsonn` instead of quietly printing the human format, because a flag
the parser does not recognise used to be dropped and the command ran on its defaults.

## `ripple index <path>...`

Builds the graph and writes it to `<root>/.ripple/graph.redb`. Defaults to `.` when no
path is given.

Languages: TypeScript, TSX, Python, Rust, Elixir, Go, Gleam, Ruby, PHP, Java, Scala,
Kotlin, C#, C, C++, Svelte, Vue, HTML, GraphQL, GDScript. Go and Gleam need `--calls lsp` for
their call graph, and GraphQL has no call query (a schema declares types, it does not
call anything); the rest resolve calls from the source.
OpenAPI and Swagger documents are read too — as endpoint declarations, not as code.
An `.html` file's `<script>` block is parsed as TypeScript in place, so its symbols
and call edges resolve like a `.ts` file's — the seam single-file components
(`.vue`, `.svelte`) build on.

Pass **several paths** to index separate repositories as one graph — this is how
cross-repo tracing works, and it is the only way to get it, since git co-change cannot
bridge two histories. Module paths are namespaced per root so identical relative paths in
two repos do not collide.

Resolution runs once over every root, so an import that names a package another indexed
repo declares lands on that repo's source. Measured on a real pair (`apps/web` +
`packages/shared`): the `Tag` interface in `shared/src/types.ts` reaches 11 files in
`web`, through the package name and its barrel. Such an edge is priced at `0.85 ×` an
in-repo one — the two working trees being one program is an assumption, not something the
import says.

Two things deliberately stay inside a root: a repo's tsconfig `paths`/`baseUrl` (both
repos defining `@/*` mean different directories) and name-guessed resolution — a bare
identifier matching in the other repo. So indexing a second repository never changes the
first one's edges, which is asserted by a test.

The graph lives under the **first** root. Every other root gets a
`.ripple/index-root` pointer to it, so `cd packages/shared && ripple review` answers from
the shared graph instead of creating an empty one beside it. A pointer whose database has
gone is an error naming it, not a silently empty answer.

A graph written by an older ripple whose on-disk format this build cannot read is
deleted and rebuilt: indexing rewrites every table anyway, so there is nothing to
migrate. A *query* against one says so and names the command to run, rather than
surfacing redb's `Manual upgrade required`.

When a cross-service boundary is involved, the summary also reports what did *not*
match:

```
cross-service: 23 consumer selection(s) matched no provider (22 GraphQL field(s); `ripple dangling` lists the other 1 call(s)), 6 provider key(s) nothing consumes
```

GraphQL misses are fields matched through the schema and stay a count; the rest are
calls with a site, which `ripple dangling` lists. Neither number is a defect count: a selection on a scalar field has no resolver to
find, and a schema field nothing calls is ordinary. They are there because the
alternative is silence: 11 GraphQL operations were once lost to a codegen casing
convention, and the edge count alone could not say so.

Re-running is incremental: unchanged files are reused from the content cache. The summary
line reports added / changed / unchanged / removed alongside the node and edge counts.

The CLI has no watcher: after you edit code, re-index, or pass `--sync` to `impact` and
`review` to answer from the working tree without writing anything. A running
[`ripple daemon`](daemon.md) re-indexes the projects registered with it on save, which keeps
`.ripple/graph.redb` current for every command here. Either way you get a warning. `impact`, `neighbors` and `review` hash the files their answer rests on
and compare against the index, so an answer built from edited code says so on stderr —

```
⚠ 1 of 1 files in this answer changed since indexing (a.ts) — re-run `ripple index`
```

— instead of handing you a renamed function with a `0.95` next to it.

`impact` and `review` also accept **`--sync`**: instead of warning, they rebuild the
graph from the working tree in memory before answering — the extract cache is reused for
unchanged files, only the changed ones are re-parsed, and nothing is written to disk. So
`review --sync` reviews your *uncommitted* diff against a graph that already includes it,
and `impact newThing --sync` finds a symbol you just added without a re-index. It costs a
warm re-index today; the plan to make it proportional to the edit — and a resident daemon
that pays it ahead of time — is [17 — Keeping the graph in sync](../design/17-keeping-the-graph-in-sync.md).

Concurrent runs no longer collide either: redb allows a single writer at a time, so any
process — a second `ripple index`, or a query issued while one is running — waits up to
30s and then reports which database is held, rather than surfacing `Database already open.
Cannot acquire lock.` A query during an index is the common case, and it used to fail
instantly advising you to run `ripple index`, which was exactly what was running.

### `--calls lsp`

Ask each root's language server for the call edges of files whose language has **no
`refs.scm`** — where a server is the only possible source. Everywhere else LSP only grades
edges ripple already extracted (`impact --verify lsp`); here it produces them, at
confidence 0.7 with `source: LspVerified`.

Two languages use this today: **Go** (via `gopls`) and **Gleam** (via `gleam lsp`). Without the flag a Go index has symbols and
co-change but no call graph; with it, `impact` answers. `--calls-budget` caps the whole
pass (default 120s) and any file it could not reach is named in the report. Verdicts are
cached by file content hash, so a re-index of unchanged files contacts no server —
measured 12s cold, 0.33s warm on 81 files.

A server that cannot do `callHierarchy` but can do `references` — `gleam lsp` is the case —
produces `References` edges instead of `Calls`. A reference may be a type mention rather
than a call, so it is a weaker claim and gets its own edge kind; it still shows up in
`impact`, `path` and `neighbors`. Yield depends on the server having a project it can load:
232 Gleam files in aegis gave 2431 edges, while 208 `.gleam` files scattered through a repo
with no `gleam.toml` gave 98.

## `ripple locate <task words...>`

The front door for a task you can only describe, not name yet. Give it the task in plain
words and it returns the symbols to start from, ranked across every indexed repo. It
matches the words against symbol names, module paths, endpoint routes, and doc comments
(splitting `camelCase` and `snake_case`, and a trailing plural). The text match decides
the order: a word counts more the fewer symbols in the graph match it, and a symbol that
matches more of the task outranks one that matches a single word well. Graph centrality
and per-symbol risk order the symbols the text cannot tell apart.

Each seed line shows its kind, `file:line`, the fields that matched (`why`) and its
dependent count, followed by the text of its definition line. `--touches` adds a one-hop
preview of what each seed touches; it is off by default because it made up most of an
answer's size and `impact` gives the same thing ranked. `--budget` defaults to 10; when the cut
falls inside a run of equally-ranked candidates it says so, so a thin ranking is never
mistaken for a confident one. Use this before `impact`/`neighbors`, which want the exact
name `locate` hands you.

Task text that starts with `--` (an issue title quoting a flag) goes after `--`, which ends
flag parsing: `ripple locate --root ../api -- --replace flag`. Every word after it is task
text, even one spelled like a flag of `locate`. The same holds for `search`.

## `ripple search <words...>`

Symbols by name, best match first: a whole word of the name outranks a prefix, which
outranks a substring, which outranks a hit on the module path. The same ranking as the MCP
`search` tool. Each row is `Kind name (file:line)  <definition line>`. `--budget` defaults
to 20 and the cut is reported. Use it when you know roughly what a symbol is called;
`locate` is for a task you can only describe.

## `ripple impact <symbol>...`

The risk-ranked blast radius: what depends on this symbol, ordered by how much of the
change reaches it scaled by how risky it is. Accepts more than one symbol to model a
multi-symbol change.

Each line carries the edge kind it was reached by, the confidence that the dependency
exists (the product of the edge confidences along the path, so the edge's own at depth 1),
the depth it was found at (`d1`, `d2`, ...), and the file and line it lives on. The score
on the left is the ranking key: the propagated weight, which also decays per hop, times
the symbol's risk. `--json` carries `confidence`, `weight` and `depth` separately.
`--budget` defaults to 20.

A name that matches several symbols exactly seeds all of them and says so — six unrelated
`run`s across three languages produce one union that otherwise reads like one symbol's
blast radius. `--in-file <substr>` narrows the seeds to symbols whose path contains the
substring, and no match is an error rather than an empty answer. Two of them in one file
(`LineBuffer::fill` and `LineBufferReader::fill`) are told apart by qualified name, which
the note lists with each one's file and line instead of suggesting `--in-file`.

## `ripple review [<base>]`

Ranks the symbols changed in a diff by review priority — risk × downstream reach — with a
reason on each line. With no `<base>` it diffs the working tree against `HEAD`; give it a
rev (`HEAD~3`, a branch, a merge base) to review a range. Each row gives the symbol's line
range (`file:start-end`), which is the hunk to open. Each changed line is credited to the innermost symbol that contains
it, so adding a method reports the method, not also the class around it; a container is
listed only for lines none of its members cover, and the file itself only for top-level
lines (imports, module statements). A hunk that only deletes lines changes the symbol around the gap
it leaves, and its deleted lines count as that symbol's changed lines.

Each row says how the tests reach the symbol: `tests` is `direct` (a test exercises it),
`transitive` (tests reach it only through other code, with the nearest one in
`nearest_test`), `none`, or `unknown` when the repository has no tests ripple can see. Only
`none` is flagged `untested`: most tests reach code through a public entry point, and "no
direct test" is not "untested". `tests_to_run` lists every test that reaches any changed
symbol, nearest first, with `shown` and `total`. `impact` carries the same list for the
symbol you asked about, and the human output ends with it.

`missing_cochange` lists files that usually change with one the diff touches and are absent
this time, as `{shown, total, weak, files}`. Each entry names the changed file that predicts
it (`partner`), the pair's coupling `score`, and the counts behind it: `together` of the
partner's `partner_commits` commits also touched the absent file (`module_commits` is that
file's own count), and `share` is `together / partner_commits`. Rows are ordered by `share`,
and a file in fewer than 30% of the partner's commits is left out and counted in `weak`.
`score` divides by the smaller file's count, so a file that changed 6 times, always beside a
`main.rs` that changed 59 times, scores 1.0; from a diff to `main.rs` it is a 10% event. The
counts come from the overlay cache `index` writes; a count that cannot be read is `null`, and
such a row is kept.

The risk reasons (`high churn`, `high bug-density`) compare against the whole repository,
so in an actively developed area every row can clear them. When more than half of four or
more changed symbols share one, it is said once in `notes` (printed under the header)
instead of on every row. The scores themselves are unchanged. A base git cannot resolve is an error naming
it, never an empty review: a typo used to print "no changes to review" and exit 0.

`base_diff` compares each file the diff touched with its version at the base (`HEAD`
without one), parsed with the same extractor:

- `deleted`: symbols the base had and the working tree does not, each with the `callers`
  still referencing it. Callers come from the last index's edges into the symbol and from
  dangling imports, so they are found even when the index was rebuilt after the deletion.
- `signature_changed`: symbols whose parameter list changed, with the old and new list and
  the bounds a call must meet (`min`, and `max`, which is `null` behind a rest parameter),
  plus the callers the diff did not touch.
- `arity_mismatch`: calls whose argument count fit the old signature and does not fit the
  new one. A count syntax cannot tell (a spread argument) is never reported.
- `calls_changed`: names each surviving symbol calls now and did not before (`gained`),
  and the reverse (`lost`).
- `removed_routes`: provider keys (HTTP and RPC routes, pub/sub topics, tables) a touched
  file declared at the base and no longer does, with the `consumers` that still call them
  and that nothing else serves. Consumers in every indexed repository count, which is what
  indexing a frontend and its API together is for.
- `new_unserved`: consumer calls the diff added that no indexed provider serves.

GraphQL fields are not in either list: their consumers are operations matched through
the schema, not keys.

Parameter lists are read from the grammar's `parameters` field, so a language whose
grammar has none (Elixir) has no signature to compare. The human output prints the
referenced deletions and the arity mismatches first. If a base cannot be read or parsed
the comparison is skipped with a warning on stderr and `base_diff` is `null`; the rest of
the review still answers.

`unserved` lists the cross-service calls in the touched files that no indexed provider
serves, as the graph last saw them (see `ripple dangling`).

`dangling` lists references to names their in-repo target does not define (see
`ripple dangling`) whose file is in the diff, or whose import names a file in the diff. The
second kind is how a deleted function's callers show up: their imports in untouched files now
name something that is gone. Use `--sync` on uncommitted work, or the records describe the
last index.

Both carry `known`. It is `false` when the index was written by a ripple that kept neither
record, and then an empty list means nothing was checked; run `ripple index` once.

## `ripple neighbors <symbol>`

One hop, unranked. `--in` for callers and importers, `--out` for callees and imports;
`--depth N` to go further. Use this when you want the raw graph rather than a judgement
about it — `impact` is the ranked version.

Each row ends with `(file:line)` and that line's text: for a caller (`--in`) the call site,
for a callee (`--out`) its definition. `--json` carries the same `line`.

Edge kinds surfaced: `Calls`, `Imports`, `ChangesWith`, `GraphqlCall`, `DbQuery`.

`--in` on a type (a class, a struct, an Elixir module) also lists callers of its members
from outside the type, each marked `→ member`, since code reaches a module by calling its
functions. A name can be given as `Owner.member` or `Owner::member` when the member's own
name is ambiguous. The two separators are interchangeable in every language: `Arms.load`
finds the Rust method `Arms::load`, and a Rust field and method sharing a name are both
returned.

`--json` prints one object, `{direction, lookup, shown, total, neighbors}`, however many
symbols the name matched. Each row names the matched symbol it answers about in `target` /
`target_module`.

When a name matches loosely or more than once, the note saying so goes to stderr. In `--json`
output `impact` and `path` carry it as `lookups`, and `neighbors` and `risk` as `lookup`:
the match rule (`exact`, `qualified_suffix`, `substring`, or `file` for a `risk` path), the
candidate count, `ambiguous`, and the first matched symbols.

Every `--json` row that names a symbol carries `symbol`, `qualified`, `kind`, `module` and
`line`, and every budgeted answer `shown` and `total`. The MCP tools and the daemon return
these same documents, from the same code. An `impact` row also has `site_line`, where it
uses the symbol it was reached from. Every `--json` answer also carries `stale`, the files it
names that changed since indexing (always empty under `--sync`), because the stderr warning
never reaches a caller that parses stdout.

## `ripple path <from> <to>`

How does A reach B? Routes along the dependency direction, shortest first, each annotated
with the product of the edge confidences along it. `from` and `to` match exactly or
partially against symbol and file names. `--depth` defaults to 6 hops, `--limit` to 3
routes.

## `ripple risk <symbol|file>`

The git-derived score for one target, broken into its terms:

```
crates/resolve/src/lib.rs (crates/resolve/src/lib.rs)
  composite 0.92 | churn 0.96 bug 0.81 ownership 0.00 fanout 0.99
```

All terms are percentiles within this corpus, so they are relative to the repository, not
absolute. A term with no variance across the corpus is dropped from the composite rather
than counted — which is why `ownership` reads `0.00` in a single-author repository.

`bug` is the share of commits touching the file that matched a fix or revert pattern. It
is a heuristic about commit messages, not a defect count.

## `ripple dangling`

References to a name their in-repo target does not define: an import of something the
imported file neither defines nor re-exports, a call through such an import, or a member
call on a namespace import (`import * as u`) whose file has no such member. In Python, JS,
Ruby or Elixir each one is a runtime error nothing else reports. Most certain first:

```
dangling references, most certain first (2 of 2):
  0.90  Import gone (src/app.ts:1)  → src/util.ts
  0.90  Call gone (src/app.ts:5) in main  → src/util.ts
```

They are records, not edges: there is nothing to point an edge at. The confidence says how
sure resolution is that the name is missing rather than reached a way it does not model:
0.9 when the target defines and re-exports nothing else, 0.6 when it re-exports (a chain
may carry the name), 0.5 for a language whose package search stands in for unmodelled
re-exports (Rust's `pub use`), and 0.8 for a member on a namespace import. A name the target
defines without exporting is not reported, nor a file that exports nothing ripple can see.
It first lists the cross-service calls no indexed provider serves (a fetch of a route
nothing declares, a publish to a topic nothing handles), each with the symbol making it.
`index` used to print only how many there were. GraphQL operations are matched field by
field through the schema, so their misses stay a count in the `index` summary.

`--budget` caps the rows of each list (default 50); `--json` gives
`{shown, total, known, dangling, unserved: {shown, total, known, calls}}`. `known: false`
means the index predates these records, and the command says so instead of reporting none.
`index` prints both counts.

## `ripple parse <file>`

Dumps the symbols one file's adapter extracts. This is a debugging tool for adapter work —
if a symbol is missing from `impact`, check whether it was ever extracted.

## `ripple mcp`

Speaks MCP over stdio for AI agents. Indexes first if the graph is missing. See the
[MCP reference](mcp.md).

## `ripple daemon`

A resident, file-watching index server. `ripple daemon register <path>` builds a project and
watches it; every save re-indexes it and rewrites `.ripple/graph.redb`. Registrations persist
across restarts. See the [daemon reference](daemon.md).

## `ripple eval`

Measures ripple against a held-out slice of git history: the newest `--commits N` commits
become the test set and the pair counts come only from older history, so co-change cannot
score itself on data it trained on. `--skip N` moves the window back.

Two other modes:

- `--oracle lsp` compares ripple's call edges against a language server's answers.
  `--sample N` (default 25) picks how many symbols to check, `--granularity function|file`
  how strictly to compare.
- `--risk` asks whether risk ranks the files that actually get fixed.
- `--review` asks the review-targeting question `--risk` can't: within the one change that
  introduced a bug, does `review` rank the defective symbol high? It mines an SZZ corpus —
  fix commits whose removed lines blame back to one introducing commit (`--converge`,
  default 0.6) that escaped for `--escape-days` (default 7) — indexes the tree checked out
  **at each introducing commit** (a throwaway `git worktree`, so the on-disk index is
  untouched), and reports the mean normalized rank of the defective symbol against the 0.5
  chance line. `--cases N` bounds the corpus, `--budget N` sets the hit@budget cutoff.
- `--vs-grep` asks the blunt question: does the graph beat plain grep? Ground truth is
  held-out co-change — for each file a test commit touched, the *other* files it touched.
  Ripple ranks the rest of the repo by dependency reach (`impact`); grep ranks it by shared
  identifiers (the files that mention a name the seed defines — what you'd grep for without
  ripple). Both get the same `--budget` k; it reports recall@k and MRR for each, plus the
  random floor. On small, consistently-named repos grep nearly ties; the graph's lead grows
  with size and cross-file/cross-language coupling (measured 3.3× grep on a real Elixir API,
  2× on a TS app).

  It also prices each answer in output tokens, estimated as characters / 4: ripple's is the
  `impact` text down to its k-th distinct file; grep's is what `grep -rnw` for the seed's
  names prints, cut to its top k files and in full. `~tokens/true file` divides that by the
  co-changed files found in the top k. The grep query is every name the seed defines, more
  than a person would type, so read grep's cost as an upper bound.

This is how the numbers in the [dogfood log](../design/12-dogfood-log.md) were produced,
including the ones that turned out to be wrong. When there is nothing to evaluate it says
so rather than reporting `0.0%`.

## `ripple stats`

How ripple is used in practice, read from Claude Code transcripts (`~/.claude/projects` by
default, or `--transcripts <dir>`; `--project` / `--exclude` filter by path substring,
`--days N` by file age). It counts ripple lookups and text searches (grep, rg, find and
the Grep/Glob tools; a `grep` reading a pipe is a filter and is not counted), the tokens
their results cost (characters / 4), and what the agent did next:

- **used**: a file the result named was read or edited within the next 8 tool calls,
  before any other lookup;
- **searched again**: another lookup came first;
- **empty**: the result named no file.

It also groups the lookups made before each edit and compares stretches that used ripple
with those that did not. All of it is observational. "Used" says an answer was acted on,
not that it was right, and ripple tends to be reached for on the harder tasks, which
inflates its per-edit cost. `eval --vs-grep` is the controlled comparison.

To compare fairly on real work, assign sessions at random. `--arms <file>` (default
`$XDG_STATE_HOME/ripple/ab.jsonl` when it exists) reads lines of
`{"session_id": "...", "arm": "..."}`, written by a session-start hook that also keeps
ripple out of `holdout` sessions. The latest row for a session wins, so a holdout session
switched back to ripple mid-way can be logged under its own arm (`switched`). The report then adds one row per arm: edits, the
model's context and output tokens per edit (from each message's `usage`, subagents
included), lookups per edit, and ripple calls (which should be zero in the holdout arm).
Edits are counted from the file-editing tools only (Edit, MultiEdit, Write, NotebookEdit),
so a session that edits through the shell is undercounted in either arm.

## `ripple lsp doctor`

Reports which languages are indexed here and whether a language server is installed to
sharpen them:

```
language servers for /home/qwexvf/projects/ripple
  indexed languages: elixir, graphql, rust, tsx, typescript

  typescript (typescript-language-server)
    missing  not installed — this language is indexed, so its edges stay tree-sitter only
```

`--budget` (default `10s`) bounds how long a server is given to answer before it is
dropped, so a slow server cannot stall the run.

### Verification with `--verify lsp`

`impact` and `review` accept `--verify lsp`, which upgrades call edges using a language
server before ranking. `--verify-budget` (default `2s`) bounds the wait. When a server
contradicts an edge, `--floor-contradicted` keeps it at minimum confidence and
`--drop-contradicted` removes it. Design notes in
[11-lsp-integration.md](../design/11-lsp-integration.md).

## `ripple lsp trust [--root <path>]`

Configure servers in **`~/.config/ripple/lsp.json`** (or `$XDG_CONFIG_HOME/ripple/lsp.json`,
or `$RIPPLE_LSP_CONFIG`). That file is outside every repository and is always applied.

A `.ripple/lsp.json` *inside the repository being analysed* is different: it names a command
that ripple would execute, and the repository is not necessarily yours. It is therefore read
and reported but **not obeyed**:

```
⚠ ignored /path/to/repo/.ripple/lsp.json — a config inside the repository names commands to run,
  and this root is not trusted. Nothing from it was used:
    go: /bin/touch
  Move it to /home/you/.config/ripple/lsp.json to apply it everywhere,
  or run `ripple lsp trust` if you wrote this repository's copy yourself.
```

`ripple lsp trust` records the root in `~/.config/ripple/trusted-roots` — an exact path per
line, so trusting one checkout never trusts a sibling or a nested repo. `RIPPLE_TRUST_REPO_LSP=1`
does the same for CI. Nothing writes trust into the repository itself.
