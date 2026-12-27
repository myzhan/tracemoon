//! Shared query options and the versioned, single-document response contract.
use crate::error::{Result, TracemoonError as Error};
use clap::{Arg, ArgMatches, Command};
use serde_json::{json, Value};

pub fn arg(name: &'static str) -> Arg<'static> {
    Arg::new(name).long(name).takes_value(true)
}

pub fn page_args() -> Vec<Arg<'static>> {
    vec![
        arg("limit").help("Page size (1..1000)"),
        arg("offset").help("Rows to skip"),
        arg("fields").help("Comma-separated item fields"),
        arg("max-output-bytes").help("JSON response budget (1024..16777216, default 262144)"),
    ]
}

pub fn cli(app: Command<'static>) -> Command<'static> {
    let mut app = app
        .arg(
            arg("format")
                .possible_values(["json", "text", "html"])
                .global(true)
                .help("Response format (html only for mem report)"),
        )
        .arg(
            Arg::new("quiet")
                .long("quiet")
                .short('q')
                .global(true)
                .help("Suppress profiler logs and statistics"),
        )
        .subcommand(
            Command::new("ps")
                .about("List possible Lua/skynet targets by executable name")
                .args(page_args()),
        )
        .subcommand(
            Command::new("doctor")
                .about("Check platform and optional PID without stopping it")
                .arg(arg("pid").short('p')),
        )
        .subcommand(
            Command::new("services")
                .about("Enumerate skynet Lua services")
                .arg(arg("pid").short('p').required(true))
                .arg(crate::config::lua_version_arg())
                .args(page_args()),
        )
        .subcommand(crate::mcp::cli());
    for (name, about) in [
        ("report", "Rank locations or export stacks from a .tprof"),
        ("callers", "Find direct callers of a sampled Lua location"),
        ("callees", "Find direct callees of a sampled Lua location"),
        ("diff", "Compare locations in two CPU profiles"),
        ("analyze", "Show CPU observations with supporting counts"),
        ("timeline", "Inspect timestamped ticks in a .tprof"),
    ] {
        let mut cmd = Command::new(name)
            .about(about)
            .args(page_args())
            .arg(Arg::new("input").required(true))
            .arg(crate::config::service_arg());
        if name == "diff" {
            cmd = cmd.arg(Arg::new("after").required(true));
        }
        if matches!(name, "callers" | "callees") {
            cmd = cmd
                .arg(arg("source").required(true))
                .arg(arg("line").required(true));
        }
        if name == "report" {
            cmd = cmd
                .arg(
                    arg("output")
                        .short('o')
                        .help("Export all selected stacks as .svg or collapsed text"),
                )
                .arg(arg("top").conflicts_with("limit"));
        }
        app = app.subcommand(cmd);
    }
    app
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Options {
    pub command: String,
    pub json: bool,
    pub quiet: bool,
    pub limit: usize,
    pub offset: usize,
    pub max_bytes: usize,
    pub fields: Vec<String>,
    pub args: ArgMatches,
    pub services: Vec<String>,
    pub show_values: bool,
}

impl Options {
    pub fn parse(name: &str, args: &ArgMatches) -> clap::Result<Self> {
        let mut q = Self {
            command: name.to_owned(),
            args: args.clone(),
            json: args.value_of("format") == Some("json"),
            quiet: args.is_present("quiet"),
            ..Default::default()
        };
        if args.value_of("format") == Some("html") && name != "mem report" {
            return Err(invalid("HTML output requires mem report"));
        }
        let number = |key: &str, default: usize, min, max| -> clap::Result<usize> {
            let Some(v) = q.value(key) else {
                return Ok(default);
            };
            v.parse()
                .ok()
                .filter(|v| (min..=max).contains(v))
                .ok_or_else(|| invalid(&format!("--{key} must be in {min}..={max}")))
        };
        let limit = number("limit", number("top", 20, 1, 1000)?, 1, 1000)?;
        let offset = number("offset", 0, 0, usize::MAX - 1000)?;
        let max_bytes = number("max-output-bytes", 262144, 1024, 16777216)?;
        number("line", 1, 1, i32::MAX as usize)?;
        number("timeout-ms", 1500, 1, 86_400_000)?;
        if !q.json
            && matches!(name, "mem report" | "mem inspect")
            && (q.flag("redact") || q.flag("no-preview"))
        {
            return Err(invalid("Use --format json with --redact or --no-preview"));
        }
        number("min-bytes", 0, 0, usize::MAX)?;
        number("max-depth", 64, 1, 64)?;
        number("max-paths", 3, 1, 100)?;
        number("timeline-limit", 100000, 1, 1000000)?;
        if let Some(pid) = q.value("pid") {
            if !pid.parse::<i32>().is_ok_and(|n| n > 0) {
                return Err(invalid("PID must be a positive integer"));
            }
        }
        q.limit = limit;
        q.offset = offset;
        q.max_bytes = max_bytes;
        q.show_values = q.value("redact") == Some("none") && !q.flag("no-preview");
        if let Some(fields) = q.value("fields") {
            q.fields = fields.split(',').map(|s| s.trim().to_owned()).collect();
        }
        if args.try_contains_id("service").unwrap_or(false) {
            q.services = args
                .values_of("service")
                .into_iter()
                .flatten()
                .map(String::from)
                .collect();
        }
        Ok(q)
    }

    pub fn flag(&self, key: &str) -> bool {
        self.args.try_contains_id(key).unwrap_or(false)
    }
    pub fn value(&self, key: &str) -> Option<&str> {
        self.flag(key).then(|| self.args.value_of(key)).flatten()
    }
    pub fn number(&self, key: &str, default: usize) -> usize {
        self.value(key)
            .and_then(|s| s.parse().ok())
            .unwrap_or(default)
    }
    pub fn page(&self, mut data: Value, total: usize, items: impl Iterator<Item = Value>) -> Value {
        // Avoid building a full requested page of large paths or stack dumps
        // when only a few rows can fit on the wire.
        let mut bytes = 0usize;
        let mut page = Vec::new();
        for mut item in items.skip(self.offset).take(self.limit) {
            if !self.fields.is_empty() {
                if let Some(obj) = item.as_object_mut() {
                    obj.retain(|k, _| self.fields.contains(k));
                }
            }
            bytes = bytes.saturating_add(item.to_string().len());
            if !page.is_empty() && bytes > self.max_bytes {
                break;
            }
            page.push(item);
        }
        let items = page;
        let returned = items.len();
        data["items"] = Value::Array(items);
        data["total"] = json!(total);
        data["offset"] = json!(self.offset);
        set_page(&mut data, self.offset, returned, total);
        data
    }
}

fn set_page(data: &mut Value, offset: usize, returned: usize, total: usize) {
    let next = offset + returned;
    data["returned"] = json!(returned);
    data["truncated"] = json!(next < total);
    data["next_offset"] = json!((next < total).then_some(next));
}

pub fn invalid(message: &str) -> clap::Error {
    clap::Error::raw(clap::ErrorKind::InvalidValue, message.to_owned())
}

fn code(e: &Error) -> (&'static str, bool) {
    match e {
        Error::Config(_) => ("INVALID_ARGUMENT", false),
        Error::ProcessNotFound { .. } => ("PROCESS_NOT_FOUND", false),
        Error::ProcessExited => ("PROCESS_EXITED", false),
        Error::LuaStateNotFound => ("LUA_STATE_NOT_FOUND", true),
        Error::PermissionDenied { .. } => ("PERMISSION_DENIED", false),
        Error::Io(e) | Error::MemoryRead { source: e, .. }
            if e.kind() == std::io::ErrorKind::PermissionDenied =>
        {
            ("PERMISSION_DENIED", false)
        }
        Error::Io(e) if e.kind() == std::io::ErrorKind::NotFound => ("FILE_NOT_FOUND", false),
        Error::Io(_) => ("IO_ERROR", false),
        Error::MemoryRead { .. }
        | Error::InvalidLuaState { .. }
        | Error::CallInfoLoop { .. }
        | Error::MaxStackDepthExceeded { .. } => ("INVALID_SAMPLE", true),
        Error::UnsupportedLuaVersion { .. } => ("UNSUPPORTED_LUA_VERSION", false),
        Error::Incomplete => ("INCOMPLETE_CAPTURE", false),
        Error::Partial { source, .. } => code(source),
        Error::Other(_) => ("OPERATION_FAILED", false),
    }
}

pub fn response(command: &str, result: Result<Value>) -> Value {
    let (data, error) = match result {
        Ok(data) => (data, None),
        Err(Error::Partial { data, source }) => (*data, Some(*source)),
        Err(err) => (Value::Null, Some(err)),
    };
    let partial = data["incomplete"] == true || error.is_some() && !data.is_null();
    json!({"schema_version":1,"tool_version":env!("CARGO_PKG_VERSION"),"command":command,
        "ok":error.is_none(),"partial":partial,"data":data,
        "error":error.map(|e|{let (code,retryable)=code(&e);json!({"code":code,"message":e.to_string(),"retryable":retryable})})})
}

/// Keep a valid document and a usable cursor even when a page exceeds the byte budget.
pub fn bounded(mut response: Value, budget: usize) -> Value {
    let budget = if budget == 0 { 262144 } else { budget };
    while response.to_string().len() >= budget {
        let data = &mut response["data"];
        if let Some(items) = data
            .get_mut("items")
            .and_then(Value::as_array_mut)
            .filter(|v| v.len() > 1)
        {
            let n = items.len() / 2;
            items.truncate(n);
            let offset = data["offset"].as_u64().unwrap_or(0) as usize;
            let total = data["total"].as_u64().unwrap_or(0) as usize;
            set_page(data, offset, n, total);
        } else if let Some(field) = ["heaps", "services", "longest_repeats"]
            .into_iter()
            .find(|&k| data.get(k).is_some_and(|v| v.is_array()))
        {
            if let Some(obj) = data.as_object_mut() {
                obj.remove(field);
                obj.insert(format!("{field}_omitted"), json!(true));
            }
        } else {
            let artifact = data
                .get("artifact")
                .and_then(Value::as_str)
                .filter(|s| s.len() < budget / 8)
                .map(str::to_owned);
            return json!({"schema_version":1,"tool_version":env!("CARGO_PKG_VERSION"),"ok":false,
                "command":response["command"],"partial":response["partial"],"data":artifact.map(|path|json!({"artifact":path})),
                "error":{"code":"OUTPUT_LIMIT","retryable":false,"message":"Increase --max-output-bytes or narrow --fields"}});
        }
    }
    response
}
