//! The binary's argument contract, exercised through the real executable.
//!
//! These belong outside `main.rs` because what they assert is the process:
//! what it prints, what it exits with, and — the bug that prompted them — what it
//! writes to disk when asked for help.

use std::process::Command;

fn ripple(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_ripple"))
        .args(args)
        .output()
        .expect("run ripple")
}

#[test]
fn help_prints_usage_and_succeeds() {
    for flag in ["--help", "-h", "help"] {
        let out = ripple(&[flag]);
        assert!(out.status.success(), "{flag} exited {:?}", out.status);
        assert!(
            String::from_utf8_lossy(&out.stdout).starts_with("usage:"),
            "{flag} printed no usage on stdout"
        );
    }
}

#[test]
fn version_prints_the_crate_version() {
    for flag in ["--version", "-V"] {
        let out = ripple(&[flag]);
        assert!(out.status.success(), "{flag} exited {:?}", out.status);
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            format!("ripple {}", env!("CARGO_PKG_VERSION")),
            "{flag} printed the wrong version"
        );
    }
}

/// The one that bit: `--help` was dropped by the flag parser, `cmd_index` fell
/// back to indexing ".", and asking a question overwrote the graph of whatever
/// directory you happened to be in.
#[test]
fn asking_a_command_for_help_indexes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("a.ts"), "export function f() {}\n").unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_ripple"))
        .args(["index", "--help"])
        .current_dir(tmp.path())
        .output()
        .expect("run ripple");

    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("usage:"));
    assert!(
        !tmp.path().join(".ripple").exists(),
        "asking for help wrote an index"
    );
}

#[test]
fn an_unknown_flag_is_an_error_not_a_default() {
    let out = ripple(&["index", "--jsonn"]);
    assert!(!out.status.success(), "an unknown flag must not succeed");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("unknown flag: --jsonn"),
        "the error must name the flag"
    );
}

/// A committed graph is restored stale by every checkout (#139), so the index
/// directory ignores itself.
#[test]
fn index_directory_ignores_itself() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("a.ts"), "export function f() {}\n").unwrap();
    let root = tmp.path().to_str().unwrap();
    assert!(ripple(&["index", root]).status.success());
    let ignore = std::fs::read_to_string(tmp.path().join(".ripple/.gitignore")).unwrap();
    assert!(ignore.lines().any(|l| l == "*"), "{ignore}");
}

/// An ambiguous name used to print one JSON array per match, back to back, which
/// no JSON parser accepts (#130). The caveat goes to stderr and into the document.
#[test]
fn ambiguous_neighbors_json_is_one_document() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir(&src).unwrap();
    std::fs::write(
        src.join("a.ts"),
        "export function handle() { return 1; }\nexport function go() { return handle(); }\n",
    )
    .unwrap();
    std::fs::write(src.join("b.ts"), "export function handle() { return 2; }\n").unwrap();
    let root = tmp.path().to_str().unwrap();
    assert!(ripple(&["index", root]).status.success());

    let out = ripple(&["neighbors", "handle", "--in", "--json", "--root", root]);
    assert!(out.status.success());
    let doc: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("stdout is one JSON document");
    assert_eq!(doc["lookup"]["candidates"], 2);
    assert_eq!(doc["lookup"]["ambiguous"], true);
    assert!(String::from_utf8_lossy(&out.stderr).contains("matches 2 symbols"));

    let human = ripple(&["path", "go", "handl", "--root", root]);
    assert!(
        !String::from_utf8_lossy(&human.stdout).contains("no exact match"),
        "the lookup caveat belongs on stderr"
    );
}

/// Result rows carry the line they point at and its text, so an agent does not
/// grep for a line it was already given the number of.
#[test]
fn rows_carry_their_line_and_its_text() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("a.ts"),
        "export function loadUser(id: string) {}\n\nexport function main() {\n  loadUser(\"a\");\n}\n",
    )
    .unwrap();
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_ripple"))
            .args(args)
            .current_dir(tmp.path())
            .output()
            .expect("run ripple");
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    run(&["index", "."]);

    let callers = run(&["neighbors", "loadUser", "--in"]);
    assert!(
        callers.contains("main (a.ts:4)  loadUser(\"a\");"),
        "a caller is shown at its call site:\n{callers}"
    );
    let callees = run(&["neighbors", "main", "--out"]);
    assert!(
        callees.contains("loadUser (a.ts:1)  export function loadUser(id: string) {}"),
        "a callee is shown at its definition:\n{callees}"
    );
    let found = run(&["search", "load", "user"]);
    assert!(
        found.contains("loadUser (a.ts:1)  export function loadUser(id: string) {}"),
        "{found}"
    );
    let located = run(&["locate", "load", "user"]);
    assert!(
        located.contains("      export function loadUser(id: string) {}"),
        "{located}"
    );
    assert!(
        !located.contains('←'),
        "the one-hop preview is opt-in:\n{located}"
    );
    assert!(run(&["locate", "load", "user", "--touches"]).contains('←'));
}

/// `ripple ... | head -1` used to panic with "failed printing to stdout: Broken
/// pipe" and exit 101 (#167).
#[cfg(unix)]
#[test]
fn a_reader_that_stops_early_is_not_a_crash() {
    use std::process::Stdio;
    let mut child = Command::new(env!("CARGO_BIN_EXE_ripple"))
        .arg("--help")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run ripple");
    // close the read end before ripple writes, which is what `head` does once satisfied
    drop(child.stdout.take());
    let out = child.wait_with_output().expect("wait for ripple");
    assert!(out.status.success(), "exited {:?}", out.status);
    assert!(
        out.stderr.is_empty(),
        "printed to stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Issue titles quote flags (`--replace, ...`), and `locate` refused them with no way
/// out: `--` itself was an unknown flag (#168). After `--` every word is task text,
/// including ones that look like this command's own flags.
#[test]
fn double_dash_ends_flags_for_free_text() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("a.ts"),
        "export function replaceFlag() { return 1; }\n",
    )
    .unwrap();
    let root = tmp.path().to_str().unwrap();
    assert!(ripple(&["index", root]).status.success());

    for cmd in ["locate", "search"] {
        let out = ripple(&[cmd, "--root", root, "--", "--replace", "flag", "--json"]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "{cmd} exited {:?}: {stderr}",
            out.status
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("replaceFlag"),
            "{cmd} found nothing: {stdout}"
        );
        // `--json` after `--` is a word to search for, not the output format
        assert!(
            serde_json::from_str::<serde_json::Value>(&stdout).is_err(),
            "{cmd} treated a word after -- as --json"
        );
    }

    let out = ripple(&["locate", "--root", root, "--", "--help"]);
    assert!(
        !String::from_utf8_lossy(&out.stdout).starts_with("usage:"),
        "--help after -- is task text"
    );
}

/// A misspelled base used to answer "no changes to review" and exit 0, the answer
/// that tells a reviewer there is nothing to look at (#185).
#[test]
fn review_against_a_missing_rev_is_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_str().unwrap();
    let git = |args: &[&str]| {
        let ok = Command::new("git")
            .args(["-C", root, "-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .expect("run git")
            .status
            .success();
        assert!(ok, "git {args:?}");
    };
    git(&["init", "-q"]);
    std::fs::write(tmp.path().join("a.ts"), "export function f() {}\n").unwrap();
    git(&["add", "a.ts"]);
    git(&["commit", "-qm", "init"]);
    assert!(ripple(&["index", root]).status.success());

    let out = ripple(&["review", "no-such-rev", "--root", root]);
    assert!(!out.status.success(), "exited 0");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("no-such-rev"), "{err}");
    assert!(ripple(&["review", "--root", root]).status.success());
}

/// Ask `ripple mcp` a list of tool calls and return each answer's JSON document.
fn mcp_answers(root: &str, calls: &[(&str, serde_json::Value)]) -> Vec<serde_json::Value> {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = Command::new(env!("CARGO_BIN_EXE_ripple"))
        .args(["mcp", "--root", root])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("run ripple mcp");
    let mut stdin = child.stdin.take().unwrap();
    for (i, (name, args)) in calls.iter().enumerate() {
        let req = serde_json::json!({
            "jsonrpc": "2.0", "id": i, "method": "tools/call",
            "params": { "name": name, "arguments": args },
        });
        writeln!(stdin, "{req}").unwrap();
    }
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| {
            let resp: serde_json::Value = serde_json::from_str(l).unwrap();
            let text = resp["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or_else(|| panic!("no result: {resp}"));
            serde_json::from_str(text).unwrap()
        })
        .collect()
}

/// `--json` and MCP answer the same question with the same document. They were
/// built separately and drifted: MCP lost the lookup rule, line numbers and
/// truncation counts the CLI had (#188).
#[test]
fn cli_json_and_mcp_give_the_same_answer() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("a.ts"),
        "export function loadUser(id: string) {}\n\nexport function main() {\n  loadUser(\"a\");\n}\n",
    )
    .unwrap();
    std::fs::write(
        tmp.path().join("b.ts"),
        "import { main } from \"./a\";\nexport function boot() {\n  main();\n}\n",
    )
    .unwrap();
    let root = tmp.path().to_str().unwrap();
    assert!(ripple(&["index", root]).status.success());
    let cli = |args: &[&str]| -> serde_json::Value {
        let mut all = args.to_vec();
        all.extend(["--json", "--root", root]);
        let out = ripple(&all);
        assert!(out.status.success(), "{all:?}: {out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    };
    use serde_json::json;
    let answers = mcp_answers(
        root,
        &[
            ("impact", json!({"symbol": "loadUser"})),
            (
                "neighbors",
                json!({"symbol": "loadUser", "direction": "in"}),
            ),
            ("risk", json!({"target": "main"})),
            ("path", json!({"from": "boot", "to": "loadUser"})),
            ("search", json!({"query": "load user", "limit": 20})),
        ],
    );
    let expected = [
        cli(&["impact", "loadUser"]),
        cli(&["neighbors", "loadUser", "--in"]),
        cli(&["risk", "main"]),
        cli(&["path", "boot", "loadUser"]),
        cli(&["search", "load", "user"]),
    ];
    for (mcp, cli) in answers.iter().zip(&expected) {
        assert_eq!(mcp, cli);
    }

    let impact = &answers[0];
    assert_eq!(impact["lookups"][0]["match"], "exact");
    let main = &impact["hits"][0];
    assert_eq!(main["symbol"], "main");
    assert_eq!(main["line"], 3, "definition line");
    assert_eq!(main["site_line"], 4, "where it calls loadUser");
    assert_eq!(answers[3]["total"], 1);
}

/// An answer built from files edited since indexing says so inside the JSON, on
/// the CLI and in MCP. The warning used to exist only on stderr, which a caller
/// parsing stdout never reads, and MCP never checked at all (#189).
#[test]
fn json_answers_name_the_files_that_changed_since_indexing() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a.ts");
    std::fs::write(
        &a,
        "export function loadUser(id: string) {}\nexport function main() {\n  loadUser(\"a\");\n}\n",
    )
    .unwrap();
    let root = tmp.path().to_str().unwrap();
    assert!(ripple(&["index", root]).status.success());
    let fresh = ripple(&["impact", "loadUser", "--json", "--root", root]);
    let doc: serde_json::Value = serde_json::from_slice(&fresh.stdout).unwrap();
    assert_eq!(doc["stale"], serde_json::json!([]));

    std::fs::write(&a, "export function loadUser(id: number) {}\n").unwrap();
    let out = ripple(&["impact", "loadUser", "--json", "--root", root]);
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["stale"], serde_json::json!(["a.ts"]));
    let mcp = mcp_answers(
        root,
        &[("impact", serde_json::json!({"symbol": "loadUser"}))],
    );
    assert_eq!(mcp[0]["stale"], serde_json::json!(["a.ts"]));
}

/// Deleting a function that is still called, and adding a required parameter to
/// one, were invisible to `review`: it saw only the symbols left after the change
/// (#196). Both come from comparing each touched file with its base version.
#[test]
fn review_compares_each_touched_file_with_its_base() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_str().unwrap();
    let git = |args: &[&str]| {
        let ok = Command::new("git")
            .args(["-C", root, "-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .expect("run git")
            .status
            .success();
        assert!(ok, "git {args:?}");
    };
    let src = tmp.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        src.join("util.ts"),
        "export function parseToken(raw: string, key: string) {\n  return raw + key;\n}\n\
         export function legacyHash(s: string) {\n  return s;\n}\n",
    )
    .unwrap();
    std::fs::write(
        src.join("api.ts"),
        "import { parseToken, legacyHash } from \"./util\";\n\
         export function handler(r: string) {\n  return parseToken(r, \"k\") + legacyHash(r);\n}\n",
    )
    .unwrap();
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-qm", "init"]);
    assert!(ripple(&["index", root]).status.success());

    std::fs::write(
        src.join("util.ts"),
        "export function parseToken(raw: string, key: string, strict: boolean) {\n  return strict ? raw : key;\n}\n",
    )
    .unwrap();
    let out = ripple(&["review", "--sync", "--json", "--root", root]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let based = &doc["base_diff"];

    let deleted = based["deleted"].as_array().unwrap();
    let legacy = deleted
        .iter()
        .find(|d| d["symbol"] == "legacyHash")
        .unwrap_or_else(|| panic!("legacyHash deleted: {based}"));
    assert!(
        legacy["callers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["module"] == "src/api.ts" && c["holder"] == "handler"),
        "the caller left behind: {legacy}"
    );

    let sig = based["signature_changed"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["symbol"] == "parseToken")
        .unwrap_or_else(|| panic!("parseToken signature: {based}"));
    assert_eq!(sig["old"]["min"], 2);
    assert_eq!(sig["new"]["min"], 3);
    assert!(sig["callers_outside_diff"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["module"] == "src/api.ts"));

    let arity = based["arity_mismatch"].as_array().unwrap();
    assert!(
        arity.iter().any(|a| a["symbol"] == "parseToken"
            && a["args"] == 2
            && a["call"]["holder"] == "handler"),
        "a two-argument call no longer fits: {based}"
    );
}

/// The index summary says how much of its unmatched count `ripple dangling`
/// lists. One total over a list that held a fraction of it read as a list cut
/// short: ripple's own tree reported 23 and listed 1, the rest GraphQL fields.
#[test]
fn index_summary_says_how_many_unmatched_calls_dangling_lists() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("client.ts"),
        "export async function ghost() {\n  return fetch(\"/api/ghost\");\n}\n",
    )
    .unwrap();
    let out = ripple(&["index", tmp.path().to_str().unwrap()]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains(
            "1 consumer selection(s) matched no provider (`ripple dangling` lists the 1 call(s))"
        ),
        "{text}"
    );
}

/// A route the diff removes while another file still calls it, and a call the
/// diff adds that nothing serves, are the cross-service breaks no language server
/// sees (#197). Both come from comparing provider and consumer keys with the base.
#[test]
fn review_names_removed_routes_still_called_and_new_unserved_calls() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_str().unwrap();
    let git = |args: &[&str]| {
        let ok = Command::new("git")
            .args(["-C", root, "-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .expect("run git")
            .status
            .success();
        assert!(ok, "git {args:?}");
    };
    let routes = tmp.path().join("src/routes/auth");
    std::fs::create_dir_all(&routes).unwrap();
    std::fs::write(
        routes.join("session.ts"),
        "import { createFileRoute } from \"@tanstack/react-router\";\n\n\
         export const Route = createFileRoute(\"/auth/session\")({\n  server: {\n    handlers: {\n      \
         GET: async () => Response.json({ ok: true }),\n    },\n  },\n});\n",
    )
    .unwrap();
    let client = tmp.path().join("src/client.ts");
    std::fs::write(
        &client,
        "export async function session() {\n  return fetch(\"/auth/session\");\n}\n",
    )
    .unwrap();
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-qm", "init"]);
    assert!(ripple(&["index", root]).status.success());

    std::fs::remove_file(routes.join("session.ts")).unwrap();
    std::fs::write(
        &client,
        "export async function session() {\n  return fetch(\"/auth/session\");\n}\n\n\
         export async function ghost() {\n  return fetch(\"/api/ghost\");\n}\n",
    )
    .unwrap();
    let out = ripple(&["review", "--sync", "--json", "--root", root]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let based = &doc["base_diff"];

    let removed = based["removed_routes"].as_array().unwrap();
    let session = removed
        .iter()
        .find(|r| r["key"].as_str().unwrap().ends_with("/auth/session"))
        .unwrap_or_else(|| panic!("the removed route: {based}"));
    assert_eq!(session["module"], "src/routes/auth/session.ts");
    assert!(
        session["consumers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["module"] == "src/client.ts" && c["holder"] == "session"),
        "the call left without a server: {session}"
    );

    let fresh = based["new_unserved"].as_array().unwrap();
    assert!(
        fresh
            .iter()
            .any(|u| u["key"].as_str().unwrap().ends_with("/api/ghost")
                && u["call"]["holder"] == "ghost"),
        "the added call nothing serves: {based}"
    );
    assert!(
        !fresh
            .iter()
            .any(|u| u["key"].as_str().unwrap().ends_with("/auth/session")),
        "a call the base already made is not new: {based}"
    );
    assert!(
        doc["unserved"]["calls"]
            .as_array()
            .unwrap()
            .iter()
            .any(|u| u["key"].as_str().unwrap().ends_with("/api/ghost")),
        "the synced graph records it too: {}",
        doc["unserved"]
    );
}
