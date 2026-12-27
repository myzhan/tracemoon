//! The machine interface is tested at the process boundary on both platforms.
use serde_json::{json, Value};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

fn cli(args: &[&str]) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_tracemoon"))
        .arg("--format=json")
        .args(args)
        .output()
        .unwrap();
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"));
    assert_eq!(doc["schema_version"], 1);
    assert_eq!(doc["ok"], out.status.success(), "{doc}");
    doc
}

fn heap(path: &Path, base: u64, size: u64) {
    let edge =
        json!({"label":"[\"sessions\"]","target":base+1,"role":"TableValue","strength":"Strong"});
    let s = json!({"schema_version":1,"tool_version":"test","lua_version":"5.4","lua_abi":"skynet-lua54",
        "pid":7,"captured_unix_secs":0,"pause_ms":0,"read_bytes":0,"limits":{"objects":5,"edges":5,"pause_ms":1,"read_bytes":1},
        "pointer_width":64,"target_endian":"little","incomplete":true,"diagnostics":["budget"],
        "heaps":[{"global":base,"services":["alpha (0000000a)"],"gc_state":0,
        "roots":[{"target":base,"label":"registry","role":"Reference","strength":"Strong"}],
        "objects":[{"address":base,"kind":"table","summary":"secret","entries":1,"shallow_bytes":123,"preview":["secret"],"edges":[edge],"metatable":0},
        {"address":base+1,"kind":"string","summary":"secret","entries":0,"shallow_bytes":size,"preview":[],"edges":[],"metatable":0}]}]});
    std::fs::write(path, s.to_string()).unwrap();
}

#[test]
fn machine_errors_and_discovery() {
    assert_eq!(
        cli(&["dump", "-p", "0"])["error"]["code"],
        "INVALID_ARGUMENT"
    );
    assert_eq!(
        cli(&["mem", "search", "missing", "--key", "k"])["error"]["code"],
        "FILE_NOT_FOUND"
    );
    assert_eq!(cli(&["doctor"])["data"]["freeze_permission"], Value::Null);
    assert_eq!(cli(&["report", "missing", "--limit", "0"])["ok"], false);
    let bad = cli(&["record", "--", "/definitely/absent", "--format=text"]);
    assert_eq!(bad["ok"], false);
}

#[test]
fn heap_queries_redact_filter_page_and_compare_without_address_identity() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.tmoon");
    let b = dir.path().join("b.tmoon");
    heap(&a, 0x2000, 10);
    heap(&b, 0x3000, 15);
    let a = a.to_str().unwrap();
    let b = b.to_str().unwrap();
    let result = cli(&[
        "mem",
        "search",
        a,
        "--key",
        "sessions",
        "--service",
        ":0000000a",
    ]);
    assert_eq!(result["partial"], true);
    assert_eq!(result["data"]["items"][0]["value_object"], "0x2001");
    assert!(!result.to_string().contains("secret"));
    let result = cli(&["mem", "refs", a, "--object", "0x2001"]);
    assert_eq!(result["data"]["items"][0]["from"], "0x2000");
    assert_eq!(result["data"]["items"][0]["strength"], "Strong");
    assert_eq!(
        cli(&[
            "mem",
            "refs",
            a,
            "--object",
            "2000",
            "--direction",
            "outgoing"
        ])["data"]["items"][0]["to"],
        "0x2001"
    );
    let paths = cli(&["mem", "paths", a, "--object", "0x2001", "--max-depth", "1"]);
    assert_eq!(paths["data"]["items"][0]["prefix_omitted"], true);
    let page = cli(&[
        "mem",
        "objects",
        a,
        "--limit",
        "1",
        "--fields",
        "address,type",
    ]);
    assert_eq!(page["data"]["next_offset"], 1);
    assert_eq!(
        page["data"]["items"][0],
        json!({"address":"0x2000","type":"table"})
    );
    assert_eq!(
        cli(&["mem", "objects", a, "--offset", "1", "--redact", "none"])["data"]["items"][0]
            ["summary"],
        "secret"
    );
    let changes = cli(&["mem", "diff", a, b]);
    assert_eq!(changes["data"]["total"], 1);
    assert_eq!(changes["data"]["items"][0]["delta_bytes"], 5);
    assert_eq!(cli(&["mem", "report", a, "-o", a])["ok"], false);
    let out = dir.path().join("result.json");
    assert_eq!(
        cli(&["mem", "report", a, "-o", out.to_str().unwrap()])["ok"],
        true
    );
    let doc: Value = serde_json::from_slice(&std::fs::read(out).unwrap()).unwrap();
    assert_eq!(doc["data"]["total"], 2);
}

#[test]
fn mcp_reuses_only_declared_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.tmoon");
    heap(&a, 0x2000, 10);
    let mut proc = Command::new(env!("CARGO_BIN_EXE_tracemoon"))
        .args(["mcp", "--allow-file"])
        .arg(&a)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = proc.stdin.take().unwrap();
    for (id, method, params) in [
        (1, "initialize", json!({"protocolVersion":"2025-06-18"})),
        (2, "tools/list", json!({})),
        (
            3,
            "tools/call",
            json!({"name":"mem","arguments":{"session":0,"action":"search","key":"sessions"}}),
        ),
        (
            4,
            "tools/call",
            json!({"name":"mem","arguments":{"session":0,"action":"report","output":"evil"}}),
        ),
        (
            5,
            "tools/call",
            json!({"name":"mem","arguments":{"session":1,"action":"report"}}),
        ),
        (
            6,
            "tools/call",
            json!({"name":"target","arguments":{"pid":7,"action":"services"}}),
        ),
    ] {
        writeln!(
            input,
            "{}",
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
        )
        .unwrap();
    }
    drop(input);
    let out = proc.wait_with_output().unwrap();
    assert!(out.status.success());
    let docs: Vec<Value> = serde_json::Deserializer::from_slice(&out.stdout)
        .into_iter()
        .map(|d| d.unwrap())
        .collect();
    assert_eq!(docs.len(), 6);
    assert_eq!(docs[0]["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(docs[2]["result"]["structuredContent"]["data"]["total"], 1);
    for doc in &docs[3..] {
        assert_eq!(doc["result"]["isError"], true);
    }
}
