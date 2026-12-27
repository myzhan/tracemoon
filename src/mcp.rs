//! Read-only stdio MCP. Resolve files at startup and keep immutable sessions.
//! Requests carry session IDs, never paths, output destinations or spawn argv.
use crate::agent::{self, arg, Options};
use crate::config::Config;
use crate::cpu::Profile;
use crate::error::{Result, TracemoonError as Error};
use crate::memory::{self, snapshot::Snapshot};
use clap::Command;
use serde_json::{json, Value};
use std::io::{BufRead, Read, Write};
use std::path::Path;

pub fn cli() -> Command<'static> {
    Command::new("mcp")
        .about("Serve read-only MCP tools over stdio")
        .arg(
            arg("allow-file")
                .multiple_occurrences(true)
                .help("Preload a .tprof or .tmoon file (repeatable)"),
        )
        .arg(
            arg("allow-pid")
                .multiple_occurrences(true)
                .help("Allow doctor and services for a PID (repeatable)"),
        )
}

enum Session {
    Cpu(Profile),
    Heap(Snapshot),
}
struct Server {
    sessions: Vec<Session>,
    pids: Vec<i32>,
}

const CPU: &[&str] = &[
    "report", "callers", "callees", "analyze", "timeline", "diff",
];
const HEAP: &[&str] = &[
    "report", "inspect", "objects", "search", "refs", "paths", "analyze", "diff",
];
const FIELDS: &[&str] = &[
    "limit",
    "offset",
    "service",
    "fields",
    "key",
    "text",
    "type",
    "sort",
    "min_bytes",
    "object",
    "direction",
    "max_paths",
    "max_depth",
    "source",
    "line",
];

fn bad() -> Error {
    Error::Config("Invalid MCP arguments or session".into())
}

impl Server {
    fn load(q: &Options) -> Result<Self> {
        let mut sessions = Vec::new();
        let mut bytes = 0u64;
        for file in q.args.values_of("allow-file").into_iter().flatten() {
            let path = Path::new(file);
            let meta = path.metadata()?;
            bytes = bytes.saturating_add(meta.len());
            if !meta.is_file() || bytes > 512 * 1024 * 1024 || sessions.len() >= 16 {
                return Err(Error::Config(
                    "MCP accepts up to 16 regular files totaling 512 MiB".into(),
                ));
            }
            sessions.push(match path.extension().and_then(|s| s.to_str()) {
                Some("tprof") => Session::Cpu(Profile::read(path)?),
                Some("tmoon") => Session::Heap(memory::load_snapshot(path)?),
                _ => return Err(Error::Config("Expected .tprof or .tmoon".into())),
            });
        }
        let pids = q
            .args
            .values_of("allow-pid")
            .into_iter()
            .flatten()
            .map(|s| s.parse::<i32>().ok().filter(|p| *p > 0).ok_or_else(bad))
            .collect::<Result<Vec<_>>>()?;
        Ok(Self { sessions, pids })
    }
    fn tools(&self) -> Value {
        let mut tools = vec![
            json!({"name":"sessions","description":"List preloaded profile and heap session IDs and permitted PIDs.","inputSchema":{"type":"object","properties":{},"additionalProperties":false}}),
        ];
        for (name, actions) in [("cpu", CPU), ("mem", HEAP)] {
            let mut props = json!({"session":{"type":"integer","minimum":0},"action":{"type":"string","enum":actions},"after":{"type":"integer","minimum":0}});
            for &key in FIELDS {
                let common = matches!(key, "limit" | "offset" | "service" | "fields");
                if !common && (name == "cpu") != matches!(key, "source" | "line") {
                    continue;
                }
                let is_number = matches!(
                    key,
                    "limit" | "offset" | "min_bytes" | "max_paths" | "max_depth" | "line"
                );
                props[key] = json!({"type":if is_number{"integer"}else{"string"}});
            }
            props["limit"] = json!({"type":"integer","minimum":1,"maximum":1000});
            props["offset"] = json!({"type":"integer","minimum":0});
            props["service"] =
                json!({"type":"string","description":"Exact registered label or :xxxxxxxx handle"});
            props["fields"] =
                json!({"type":"string","description":"Comma-separated top-level item keys"});
            let description = if name == "cpu" {
                "Query sampled locations. callers/callees need source and line. diff needs an after session."
            } else {
                props["direction"] = json!({"type":"string","enum":["incoming","outgoing"]});
                props["sort"] =
                    json!({"type":"string","enum":["shallow_bytes","entries","address"]});
                "Query a heap. search needs key or text. inspect/refs/paths need a hex object address. diff needs an after session."
            };
            tools.push(json!({
                "name":name,
                "description":description,
                "annotations":{"readOnlyHint":true},
                "inputSchema":{"type":"object","required":["session","action"],"properties":props,"additionalProperties":false}
            }));
        }
        if !self.pids.is_empty() {
            tools.push(json!({
                "name":"target",
                "description":"Check a permitted PID or list its Lua services without freezing.",
                "inputSchema":{
                    "type":"object",
                    "properties":{
                        "pid":{"type":"integer","enum":self.pids},
                        "action":{"enum":["doctor","services"],"type":"string"}
                    },
                    "required":["action","pid"],
                    "additionalProperties":false
                }
            }));
        }
        json!({"tools":tools})
    }

    fn call(&self, name: &str, args: &Value) -> Result<Value> {
        if name == "sessions" {
            let sessions: Vec<_> = self
                .sessions
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    let kind = match s {
                        Session::Cpu(_) => "cpu",
                        Session::Heap(_) => "mem",
                    };
                    json!({"session":i,"type":kind})
                })
                .collect();
            return Ok(json!({"pids":self.pids,"sessions":sessions}));
        }
        let action = args["action"].as_str().ok_or_else(bad)?;
        let mut argv = vec!["tracemoon".to_owned(), "--format=json".to_owned()];
        if name == "target" {
            let pid = args["pid"]
                .as_i64()
                .and_then(|n| i32::try_from(n).ok())
                .filter(|n| self.pids.contains(n))
                .ok_or_else(bad)?;
            if !matches!(action, "doctor" | "services") {
                return Err(bad());
            }
            argv.extend([action.to_owned(), format!("--pid={pid}")]);
            return crate::diagnostics::run(&Config::from_args(&argv).map_err(|_| bad())?.options);
        }
        match name {
            "cpu" if CPU.contains(&action) => {}
            "mem" if HEAP.contains(&action) => argv.push("mem".into()),
            _ => return Err(bad()),
        }
        argv.extend([action.to_owned(), "session".to_owned()]);
        let session = |key: &str| {
            args[key]
                .as_u64()
                .and_then(|n| self.sessions.get(n as usize))
                .ok_or_else(bad)
        };
        let after = if action == "diff" {
            argv.push("after".into());
            Some(session("after")?)
        } else {
            None
        };
        for (key, v) in args.as_object().ok_or_else(bad)? {
            if matches!(key.as_str(), "session" | "action" | "after") {
                continue;
            }
            if !FIELDS.contains(&key.as_str()) {
                return Err(bad());
            }
            let text = if let Some(n) = v.as_u64() {
                n.to_string()
            } else {
                v.as_str().ok_or_else(bad)?.to_owned()
            };
            argv.push(format!("--{}={text}", key.replace('_', "-")));
        }
        let config = Config::from_args(&argv).map_err(|e| Error::Config(e.to_string()))?;
        let q = &config.options;
        match (name, session("session")?, after) {
            ("cpu", Session::Cpu(p), other) => p.query(
                q,
                match other {
                    Some(Session::Cpu(p)) => Some(p),
                    None => None,
                    _ => return Err(bad()),
                },
            ),
            ("mem", Session::Heap(s), other) => {
                let Some(memory::MemoryCommand::Report { object, .. }) = config.memory else {
                    return Err(bad());
                };
                memory::query::query(
                    s,
                    q,
                    object,
                    match other {
                        Some(Session::Heap(s)) => Some(s),
                        None => None,
                        _ => return Err(bad()),
                    },
                )
            }
            _ => Err(bad()),
        }
    }

    fn reply(&self, msg: &Value) -> Option<Value> {
        let id = msg.get("id")?;
        let result = match msg["method"].as_str()? {
            "initialize" => {
                json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"tracemoon","version":env!("CARGO_PKG_VERSION")}})
            }
            "ping" => json!({}),
            "tools/list" => self.tools(),
            "tools/call" => {
                let params = &msg["params"];
                let name = params["name"].as_str().unwrap_or("");
                let doc = agent::bounded(
                    agent::response(name, self.call(name, &params["arguments"])),
                    65536,
                );
                json!({"isError":doc["ok"]!=true,"content":[{"type":"text","text":doc.to_string()}],"structuredContent":doc})
            }
            _ => {
                return Some(
                    json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}}),
                )
            }
        };
        Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
    }
}

pub fn serve(q: &Options) -> Result<Value> {
    let server = Server::load(q)?;
    let mut input = std::io::stdin().lock();
    let mut output = std::io::stdout().lock();
    loop {
        let mut line = Vec::new();
        let n = (&mut input).take(65537).read_until(b'\n', &mut line)?;
        if n == 0 {
            break;
        }
        if n > 65536 {
            return Err(Error::Config("MCP request exceeds 64 KiB".into()));
        }
        let reply = match serde_json::from_slice::<Value>(&line) {
            Ok(msg) => server.reply(&msg),
            Err(_) => Some(
                json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}}),
            ),
        };
        if let Some(reply) = reply {
            writeln!(output, "{reply}")?;
            output.flush()?;
        }
    }
    Ok(Value::Null)
}
