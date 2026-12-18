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
