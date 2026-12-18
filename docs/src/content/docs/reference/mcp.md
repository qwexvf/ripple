---
title: "MCP reference"
description: "Wire ripple into Claude Code, Cursor, or any MCP client — the nine tools and the contracts they honour"
sidebar:
  label: "MCP"
  order: 2
---

`ripple mcp` speaks MCP over stdio. It reports itself as `ripple`, and **indexes on first
use** if `.ripple/graph.redb` is missing — so you can point an agent at a repository that
has never been indexed and the first tool call still works.

## Setup

Claude Code:

```bash
claude mcp add ripple -- /path/to/ripple mcp --root /path/to/your/repo
```

Or by config, for any client that reads the standard shape:

```json
{
  "mcpServers": {
    "ripple": {
      "command": "/path/to/ripple",
      "args": ["mcp", "--root", "/path/to/your/repo"]
    }
  }
}
```

`--root` is the default project — where the graph lives when a call doesn't say otherwise.
To trace across repositories, index them together first (`ripple index repo-a repo-b`) and
point `--root` at the root that holds the graph.

## Targeting a project: `root`

Every tool takes an optional `root`, the mirror of the CLI's `--root`: an absolute path, or
one relative to the server's working directory. Omit it and the call answers from the root
`ripple mcp` was launched with, so existing clients need no change. A root that has never
been indexed is indexed on first use, and each project's graph is loaded once and kept for
the life of the process — so one server can answer about an API repo and a web repo in the
same session.

A path that isn't there is an error naming it (`no such project root '/nope': No such file
or directory`), never an empty graph answering "no symbol".

## Unknown arguments are errors

An argument a tool doesn't declare is rejected, naming the offending key and the accepted
ones:

```json
{"code": -32603, "message": "unknown argument for tool 'impact': 'rooot' — accepted: budget, in_file, root, symbol, symbols"}
```

A dropped key used to read as an answer: a misspelled `root` queried the launch project and
replied "no symbol 'x'", which invites the caller to conclude the code isn't there.

Values are checked against the same schema. A count must be a non-negative integer and an
enum must be one of its values, so `"direction": "In"` and `"budget": "5"` are errors
rather than an outward walk and a default-sized answer:

```json
{"code": -32603, "message": "argument 'direction' for tool 'neighbors' must be one of \"in\", \"out\", got \"In\""}
```

## Tools

Every tool also accepts `root` (see above); it is left out of the table below.

| Tool | Required | Optional | What it answers |
|---|---|---|---|
| `locate` | `task` | `budget` (10) | "Where do I start for this task?" Plain-words task in, ranked starting symbols across every repo out — each with why it matched and a blast-radius preview. **Call this first for an implement/feature task** |
| `search` | `query` | `limit` (30) | Find symbols and files by substring. **Call this first to disambiguate a known name** — the other tools want exact names |
| `impact` | `symbol` or `symbols` | `in_file`, `budget` (20) | Risk-ranked blast radius across languages and services. Several symbols model one change |
| `review_focus` | — | `base`, `budget` | Rank the symbols in a diff by review priority. No `base` means working tree vs `HEAD`. `base_diff` names deleted symbols still referenced, changed signatures, calls that no longer fit them, removed routes still called and new calls nothing serves |
| `neighbors` | `symbol` | `in_file`, `direction` (`in`/`out`, default `out`), `depth`, `limit` (50) | One hop of callers/importers or callees/imports |
| `risk` | `target` | `limit` (50) | Churn, bug-density, ownership, and the composite for a symbol or file |
| `path` | `from`, `to` | `depth` (6), `limit` (3) | How does A reach B? Shortest routes first, with the product of edge confidences |
| `explain_edge` | `from`, `to` | — | Why are these two connected? Edge kind, confidence, provenance, and site |
| `dangling` | — | `budget` (50) | References to names their in-repo target does not define, most certain first, and cross-service calls no indexed provider serves (`unserved`). Same rows as `ripple dangling --json`; `review_focus` carries the ones that touch the diff |
| `reindex` | — | — | Rebuild from current source. Call this after the agent edits code |

There is no `search` subcommand on the CLI — it exists only here, because picking the
right symbol out of several same-named candidates is an agent problem.

## Why `locate` first for a task

An agent handed "implement rate limiting on login" has no symbol yet, and the task's
words rarely appear in a function name. `locate` maps the task to code: it matches the
words against symbol names, module paths, endpoint routes, and doc comments. The text
match decides the order (rare words count more, and matching more of the task beats
matching one word well); graph centrality and risk break ties. Each returned seed
carries its `repo`, the fields that matched (`why`), its dependent count, and a one-hop
blast-radius preview (`touches`) — so one call answers "start here, and this is what it
touches" instead of a search followed by a read of every candidate and a separate
`impact`. On a cross-repo index the seeds span both repos in one ranked list.

## Why `search` for a known name

On a real repository a bare name is usually ambiguous. `search` returns each candidate
with its kind, qualified name, and module, so the agent picks deliberately instead of
guessing at the first hit and editing the wrong `getPath`. Use it once you already know
the name; use `locate` when you only know the task.

## Contracts worth relying on

**The answers are the CLI's `--json` documents.** Each tool returns exactly what the
matching CLI command prints with `--json`, built by the same code, and a test asserts the
two agree. Every row that names a symbol carries `symbol`, `qualified`, `kind`, `module`
and `line`. Every answer that looked a name up carries `lookup` (or `lookups`): which rule
matched (`exact`, `qualified_suffix`, `substring`), how many candidates, and whether the
answer is ambiguous. A substring match is a guess, and the answer says so.

**Truncation is declared.** Every budgeted result reports `{shown, total}`. Nothing is cut
silently, so an agent can tell "these are the 20 that mattered" from "these are all of
them".

**Confidence is on every edge.** `1.0` means extracted from source. Lower means inferred,
and where resolution is ambiguous ripple splits confidence across candidates rather than
emitting one fabricated edge. `explain_edge` also returns provenance — `Extracted`,
`LspVerified`, or `CoChange` — so a statistical association is never mistaken for a call.

**Output is deterministic.** Rankings sort by weight, then risk, then symbol id — a total
order, so two runs over the same graph agree and a diff of two outputs means something.

**Staleness is reported.** Every answer carries `stale`: the files it names whose content
changed since the graph was indexed. An empty list means checked and current. When the
database is rewritten under a running session (a [daemon](daemon.md) re-indexing on save,
or another `ripple index`), the next call reloads it. Without a daemon, call `reindex`
after editing code; until then `stale` says which parts of an answer are out of date.

## What it will not tell you

`impact` is only as good as the resolution underneath it. Call resolution is at a usable
level for TypeScript and Elixir; Rust and GraphQL are shallower. If a language is barely
supported, the file-granular git signals still work — but the function-level answers will
be thin, and thin is not the same as empty. Run `ripple lsp doctor` to see what is indexed
and what could be sharpened.
