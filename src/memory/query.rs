//! Offline queries over the same classified graph used by text and HTML.
use super::analyze::Graph;
use super::snapshot::{Edge, Heap, Object, Role, Snapshot};
use crate::agent::{arg, Options};
use crate::error::{Result, TracemoonError as Error};
use clap::Arg;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};

pub fn privacy_args() -> Vec<Arg<'static>> {
    vec![
        arg("redact")
            .possible_values(["values", "none"])
            .help("Hide summaries and previews by default in machine queries"),
        Arg::new("no-preview").long("no-preview"),
    ]
}

pub fn summary(s: &Snapshot) -> Value {
    json!({
        "pid": (s.pid > 0).then_some(s.pid),
        "lua_version": s.lua_version,
        "lua_abi": s.lua_abi,
        "capture_method": s.capture_method,
        "captured_unix_secs": (s.captured_unix_secs > 0).then_some(s.captured_unix_secs),
        "pause_ms": (!s.is_core()).then_some(s.pause_ms),
        "read_bytes": s.read_bytes,
        "limits": s.limits,
        "incomplete": s.incomplete,
        "diagnostics": s.diagnostics,
        "heap_count": s.heaps.len()
    })
}

fn identity(s: &str) -> (&str, Option<&str>) {
    if let Some((label, hex)) = s.strip_suffix(')').and_then(|s| s.rsplit_once(" (")) {
        if hex.len() == 8 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return (label, Some(hex));
        }
    }
    (s, None)
}

pub fn selected(h: &Heap, filters: &[String]) -> bool {
    filters.is_empty()
        || h.services.iter().any(|s| {
            let (label, handle) = identity(s);
            filters
                .iter()
                .any(|v| v == label || handle.is_some_and(|id| v.strip_prefix(':') == Some(id)))
        })
}

fn matches(o: &Object, q: &Options, key: Option<&str>) -> bool {
    if q.value("type")
        .is_some_and(|t| !o.kind.eq_ignore_ascii_case(t))
        || o.shallow_bytes < q.number("min-bytes", 0) as u64
    {
        return false;
    }
    if let Some(label) = key {
        return o.kind == "table"
            && (o.edges.iter().any(|e| {
                (e.role == Role::TableValue && e.label == label)
                    || (e.role == Role::TableKey && e.label.strip_prefix("key ") == Some(label))
            }) || o
                .preview
                .iter()
                .any(|v| v.split_once(" → ").is_some_and(|(k, _)| k == label)));
    }
    if let Some(text) = q.value("text") {
        return o.summary.contains(text)
            || o.preview.iter().any(|p| p.contains(text))
            || o.edges.iter().any(|e| e.label.contains(text));
    }
    true
}

fn capacity(o: &Object) -> Option<u64> {
    // v1 stores capacities in the table summary. Older/unknown summaries
    // provide no evidence about utilization.
    let (_, tail) = o.summary.split_once("; array capacity ")?;
    let (a, h) = tail.split_once("; hash capacity ")?;
    a.parse::<u64>().ok()?.checked_add(h.parse().ok()?)
}

fn hex(address: u64) -> String {
    format!("0x{address:x}")
}

fn refs<'a>(
    h: &'a Heap,
    object: &Object,
    outgoing: bool,
) -> impl Iterator<Item = (&'a Heap, Option<u64>, &'a Edge)> + 'a {
    let addr = object.address;
    let roots = h.roots.iter().map(|edge| (None, edge));
    let objects = h
        .objects
        .iter()
        .flat_map(|o| o.edges.iter().map(move |e| (Some(o.address), e)));
    roots
        .chain(objects)
        .filter(move |(from, e)| {
            if outgoing {
                *from == Some(addr)
            } else {
                e.target == addr
            }
        })
        .map(move |(from, e)| (h, from, e))
}

pub fn query(
    s: &Snapshot,
    q: &Options,
    address: Option<u64>,
    after: Option<&Snapshot>,
) -> Result<Value> {
    let mut data = summary(s);
    if let Some(after) = after {
        return diff(s, after, q, data);
    }
    let heaps: Vec<_> = s
        .heaps
        .iter()
        .filter(|h| selected(h, &q.services))
        .collect();
    if !q.services.is_empty() && heaps.is_empty() {
        return Err(Error::Config("No matching service in snapshot".into()));
    }
    if address.is_some_and(|a| {
        !heaps
            .iter()
            .any(|h| h.objects.iter().any(|o| o.address == a))
    }) {
        return Err(Error::Config("Object is absent from selected heaps".into()));
    }
    data["selected_heap_count"] = json!(heaps.len());
    data["values_redacted"] = json!(!q.show_values);
    if q.command == "mem refs" {
        let outgoing = q.value("direction") == Some("outgoing");
        let edges = || {
            heaps.iter().flat_map(|h| {
                h.objects
                    .iter()
                    .filter(|o| Some(o.address) == address)
                    .flat_map(move |o| refs(h, o, outgoing))
            })
        };
        let rows = edges().map(|(h, from, e)| {
            json!({
                "services": h.services,
                "from": from.map(hex),
                "to": hex(e.target),
                "root": from.is_none(),
                "label": e.label,
                "role": e.role,
                "strength": e.strength
            })
        });
        return Ok(q.page(data, edges().count(), rows));
    }
    if q.command == "mem paths" {
        let mut items = Vec::new();
        let depth = q.number("max-depth", 64);
        let cap = q.number("max-paths", 3);
        for h in heaps {
            if let Some(i) = h.objects.iter().position(|o| Some(o.address) == address) {
                let graph = Graph::new(h);
                let paths = graph.paths(i, cap + 1);
                if paths.len() > cap {
                    data["paths_limited"] = json!(true);
                }
                for parts in paths.into_iter().take(cap) {
                    let start = parts.len().saturating_sub(depth);
                    let omitted = start > 0
                        || parts
                            .first()
                            .is_some_and(|p| p.starts_with("[path prefix omitted"));
                    items.push(json!({
                        "services":h.services,
                        "path":parts[start..],
                        "prefix_omitted":omitted
                    }));
                }
            }
        }
        return Ok(q.page(data, items.len(), items.into_iter()));
    }

    let key = q.value("key").map(|s| format!("[{s:?}]"));
    let mut rows = Vec::new();
    let mut summaries = Vec::new();
    let mut shared = HashSet::new();
    let mut shared_bytes = 0u64;
    let mut graphs = Vec::new();
    for (j, h) in heaps.iter().enumerate() {
        let graph = Graph::new(h);
        let mut types = BTreeMap::new();
        let mut private = 0u64;
        let mut strong = 0u64;
        for (i, o) in h.objects.iter().enumerate() {
            if o.shared {
                if shared.insert(o.address) {
                    shared_bytes = shared_bytes.saturating_add(o.shallow_bytes);
                }
            } else {
                private = private.saturating_add(o.shallow_bytes);
                if graph.confirmed(i) {
                    strong = strong.saturating_add(o.shallow_bytes);
                }
                let bytes = types.entry(&o.kind).or_insert(0u64);
                *bytes = bytes.saturating_add(o.shallow_bytes);
            }
            if address.is_some_and(|a| o.address != a) || !matches(o, q, key.as_deref()) {
                continue;
            }
            if q.command == "mem analyze" && o.kind != "table" {
                continue;
            }
            rows.push((j, i, o));
        }
        if summaries.len() < 100 {
            summaries.push(json!({"services":h.services,"objects":h.objects.len(),"private_bytes":private,
                "strong_private_bytes":strong,"unconfirmed_private_bytes":private.saturating_sub(strong),
                "private_bytes_by_type":types,"unresolved":graph.unresolved}));
        }
        graphs.push(graph);
    }
    data["heaps"] = Value::Array(summaries);
    data["shared_bytes"] = json!(shared_bytes);
    if q.command == "mem analyze" {
        data["interpretation"]=json!("Large tables ranked by shallow bytes. Sparse means under 25% occupied with at least 64 slots. Reachability is conservative. No leak verdict.");
    }
    rows.sort_unstable_by_key(|(j, _, o)| {
        let order = match q.value("sort") {
            Some("entries") => !o.entries,
            Some("address") => o.address,
            _ => !o.shallow_bytes,
        };
        (order, o.address, *j)
    });
    let mut budget = 1_000_000;
    let count = rows.len();
    let items=rows.into_iter().map(|(j,i,o)|{
        let graph=&graphs[j];
        let mut item=json!({"services":heaps[j].services,"address":hex(o.address),"type":o.kind,"shared":o.shared,
            "shallow_bytes":o.shallow_bytes,"entries":o.entries,"strongly_reachable":graph.confirmed(i),
            "holding_path":graph.path(i)});
        if q.show_values{item["summary"]=json!(o.summary);item["preview"]=json!(o.preview);}
        if matches!(q.command.as_str(),"mem inspect"|"mem report"){
            item["reachable_bytes"]=json!(graph.reachable(i,&mut budget));
            if address.is_some(){item["paths"]=json!(graph.holding_paths(i));}
        }
        if let Some(key)=&key{
            item["value_object"]=json!(o.edges.iter().find(|e|e.role==Role::TableValue && &e.label==key).map(|e|hex(e.target)));
        }
        if o.kind=="table"{
            let cap=capacity(o);
            item["capacity"]=json!(cap);
            item["sparse"]=json!(cap.map(|n|n>=64 && o.entries.saturating_mul(4)<n));
        }
        item
    });
    Ok(q.page(data, count, items))
}

type Group = (Vec<String>, String, Option<String>);

fn groups(s: &Snapshot, q: &Options) -> BTreeMap<Group, u64> {
    let mut groups = BTreeMap::new();
    for h in s.heaps.iter().filter(|h| selected(h, &q.services)) {
        let g = Graph::new(h);
        let mut labels: Vec<_> = h
            .services
            .iter()
            .map(|s| identity(s).0.to_owned())
            .collect();
        labels.sort();
        for (i, o) in h.objects.iter().enumerate().filter(|(_, o)| !o.shared) {
            let path = g
                .business_module(i)
                .and_then(|_| g.path(i))
                .filter(|p| !p.contains("0x") && !p.contains("prefix omitted"));
            let n = groups
                .entry((labels.clone(), o.kind.clone(), path))
                .or_insert(0u64);
            *n = n.saturating_add(o.shallow_bytes);
        }
    }
    groups
}

fn diff(s: &Snapshot, after: &Snapshot, q: &Options, mut data: Value) -> Result<Value> {
    if s.lua_abi != after.lua_abi {
        return Err(Error::Config("Heap ABIs differ".into()));
    }
    if !q.services.is_empty()
        && [s, after]
            .iter()
            .all(|snapshot| !snapshot.heaps.iter().any(|h| selected(h, &q.services)))
    {
        return Err(Error::Config(
            "No matching service in either snapshot".into(),
        ));
    }
    let before = groups(s, q);
    let mut next = groups(after, q);
    data["after"] = summary(after);
    data["incomplete"] = json!(s.incomplete || after.incomplete);
    data["interpretation"]=json!("Private shallow bytes grouped by service label, type and available module path. Addresses are local to a snapshot. Growth alone does not establish a leak.");
    let mut rows = Vec::new();
    for (key, n) in before {
        let m = next.remove(&key).unwrap_or(0);
        if m != n {
            rows.push((key, n, m));
        }
    }
    rows.extend(next.into_iter().map(|(key, m)| (key, 0, m)));
    rows.sort_by(|a, b| {
        b.1.abs_diff(b.2)
            .cmp(&a.1.abs_diff(a.2))
            .then(a.0.cmp(&b.0))
    });
    let count = rows.len();
    let items = rows.into_iter().map(|((services, kind, path), n, m)| {
        json!({
            "services": services,
            "type": kind,
            "module_path": path,
            "before_bytes": n,
            "after_bytes": m,
            "delta_bytes": m as i128 - n as i128
        })
    });
    Ok(q.page(data, count, items))
}
