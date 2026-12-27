//! Portable CPU observations. The collector is opt-in so ordinary SVG and
//! collapsed recordings pay no cost for the second representation.
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufReader, BufWriter, Write};
use std::path::Path;

use crate::agent::Options;
use crate::error::{Result, TracemoonError as Error};
use crate::lua::StackFrame;
use crate::output::{Aggregator, CollapsedOutput};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Clone, Debug, Hash, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Frame {
    kind: String,
    source: Option<String>,
    line: Option<i32>,
    name: Option<String>,
    address: Option<String>,
    function_start_line: Option<i32>,
    function_end_line: Option<i32>,
}

impl Frame {
    fn from_frame(f: &StackFrame) -> Self {
        Self {
            kind: if f.is_c { "c" } else { "lua" }.into(),
            source: (!f.source.is_empty()).then(|| {
                if f.literal_source {
                    "[literal chunk]".into()
                } else {
                    f.source.clone()
                }
            }),
            line: (f.line > 0).then_some(f.line),
            name: (!f.name.is_empty()).then(|| f.name.clone()),
            // Resolved native PCs within the same symbol share a location.
            address: (f.is_c && f.name.is_empty() && f.func_addr != 0)
                .then(|| format!("0x{:x}", f.func_addr)),
            function_start_line: f.function_start_line,
            function_end_line: f.function_end_line,
        }
    }
    fn label(&self) -> String {
        let name = self.name.clone().unwrap_or_default();
        if self.kind == "c" {
            StackFrame::c_function(self.address.clone().unwrap_or(name), 0)
        } else {
            StackFrame::lua_function(
                self.source.clone().unwrap_or_default(),
                name,
                self.line.unwrap_or(-1),
            )
        }
        .format()
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Service {
    label: String,
    handle: String,
}

fn split(stack: &[StackFrame]) -> (Option<Service>, &[StackFrame]) {
    if let Some((root, rest)) = stack.split_last() {
        if let (Some(handle), Some(label)) = (root.service_handle, &root.raw_label) {
            let label = label
                .strip_prefix("[service:")
                .and_then(|s| s.strip_suffix(']'))
                .unwrap_or(label);
            return (
                Some(Service {
                    label: label.into(),
                    handle: format!(":{handle:08x}"),
                }),
                rest,
            );
        }
    }
    (None, stack)
}

#[derive(Serialize, Deserialize)]
struct Stack {
    service: Option<Service>,
    frames: Vec<usize>,
    count: u64,
}

impl Stack {
    fn selected(&self, q: &Options) -> bool {
        q.services.is_empty()
            || self
                .service
                .as_ref()
                .is_some_and(|s| q.services.iter().any(|v| v == &s.label || v == &s.handle))
    }
}

#[derive(Serialize, Deserialize)]
struct Tick {
    elapsed_us: u64,
    stacks: Vec<usize>,
}

#[derive(Default, Serialize, Deserialize)]
pub struct Profile {
    schema_version: u32,
    pub metadata: Value,
    frames: Vec<Frame>,
    stacks: Vec<Stack>,
    timeline: Option<Vec<Tick>>,
    timeline_truncated: bool,
}

#[derive(Default)]
pub struct Collector {
    pub profile: Profile,
    frames: HashMap<Frame, usize>,
    stacks: HashMap<(Option<Service>, Vec<usize>), usize>,
    tick_cap: usize,
    timeline_ids: usize,
}

impl Collector {
    pub fn new(q: &Options) -> Self {
        Self {
            profile: Profile {
                schema_version: 1,
                timeline: q.flag("timeline").then(Vec::new),
                ..Default::default()
            },
            tick_cap: q.number("timeline-limit", 100_000),
            ..Default::default()
        }
    }
    pub fn observe(&mut self, elapsed_us: u64, stacks: &[Vec<StackFrame>]) {
        let p = &mut self.profile;
        let mut tick = Tick {
            elapsed_us,
            stacks: Vec::new(),
        };
        for stack in stacks {
            let (service, frames) = split(stack);
            if frames.is_empty() {
                continue;
            }
            let ids: Vec<_> = frames
                .iter()
                .rev()
                .map(|frame| {
                    let key = Frame::from_frame(frame);
                    *self.frames.entry(key.clone()).or_insert_with(|| {
                        p.frames.push(key);
                        p.frames.len() - 1
                    })
                })
                .collect();
            let index = *self
                .stacks
                .entry((service.clone(), ids.clone()))
                .or_insert_with(|| {
                    p.stacks.push(Stack {
                        service,
                        frames: ids,
                        count: 0,
                    });
                    p.stacks.len() - 1
                });
            p.stacks[index].count += 1;
            if p.timeline.is_some() {
                tick.stacks.push(index);
            }
        }
        if let Some(timeline) = &mut p.timeline {
            self.timeline_ids = self.timeline_ids.saturating_add(tick.stacks.len());
            if timeline.len() >= self.tick_cap || self.timeline_ids > 2_000_000 {
                p.timeline_truncated = true;
            } else {
                timeline.push(tick);
            }
        }
    }
}

pub fn dump(q: &Options, meta: Value, stacks: &[Vec<StackFrame>]) -> Value {
    q.page(meta,stacks.len(),stacks.iter().map(|stack|{
        let (service,frames)=split(stack);
        json!({"service":service,"frames":frames.iter().rev().map(Frame::from_frame).collect::<Vec<_>>()})
    }))
}

fn invalid() -> Error {
    Error::Config("Invalid or unsupported .tprof profile".into())
}

#[derive(Default)]
struct Counts {
    own: u64,
    inclusive: u64,
}

impl Profile {
    pub fn truncated(&self) -> bool {
        self.timeline_truncated
    }
    pub fn write(&self, path: &Path) -> Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")))?;
        {
            let mut w = BufWriter::new(&mut file);
            serde_json::to_writer(&mut w, self).map_err(std::io::Error::other)?;
            w.flush()?;
        }
        file.as_file().sync_all()?;
        file.persist(path).map_err(|e| e.error)?;
        Ok(())
    }

    pub fn read(path: &Path) -> Result<Self> {
        let file = std::fs::File::open(path)?;
        if file.metadata()?.len() > 512 * 1024 * 1024 {
            return Err(invalid());
        }
        let p: Self = serde_json::from_reader(BufReader::new(file)).map_err(|_| invalid())?;
        if p.schema_version != 1
            || !p.metadata.is_object()
            || p.frames.iter().any(|frame| {
                !matches!(frame.kind.as_str(), "lua" | "c")
                    || frame.source.as_ref().is_some_and(|s| s.len() > 16384)
                    || frame.name.as_ref().is_some_and(|s| s.len() > 65536)
                    || frame.address.as_ref().is_some_and(|s| s.len() > 18)
            })
        {
            return Err(invalid());
        }
        let mut total = 0u64;
        for stack in &p.stacks {
            if stack.frames.is_empty()
                || stack.frames.len() > crate::lua::types::MAX_STACK_DEPTH + 128
                || stack.frames.iter().any(|&i| i >= p.frames.len())
                || stack.count == 0
            {
                return Err(invalid());
            }
            total = total.checked_add(stack.count).ok_or_else(invalid)?;
        }
        if p.metadata["sampled_stacks"].as_u64() != Some(total) {
            return Err(invalid());
        }
        if let Some(ticks) = &p.timeline {
            let attempted = p.metadata["ticks"].as_u64().ok_or_else(invalid)?;
            if ticks.len() > 1_000_000
                || ticks.len() as u64 > attempted
                || (!p.timeline_truncated && ticks.len() as u64 != attempted)
                || ticks.windows(2).any(|w| w[0].elapsed_us > w[1].elapsed_us)
            {
                return Err(invalid());
            }
            let mut remaining: Vec<_> = p.stacks.iter().map(|s| s.count).collect();
            let mut observations = 0;
            for t in ticks {
                observations += t.stacks.len();
                let mut seen = HashSet::new();
                for &id in &t.stacks {
                    let n = remaining.get_mut(id).ok_or_else(invalid)?;
                    *n = n.checked_sub(1).ok_or_else(invalid)?;
                    if !seen.insert(p.stacks[id].service.as_ref().map(|s| &s.handle)) {
                        return Err(invalid());
                    }
                }
            }
            if observations > 2_000_000
                || (!p.timeline_truncated && remaining.iter().any(|&n| n > 0))
            {
                return Err(invalid());
            }
        }
        Ok(p)
    }

    fn source<'a>(&'a self, q: &'a Options) -> Result<Option<&'a str>> {
        let Some(requested) = q.value("source") else {
            return Ok(None);
        };
        let mut candidates = HashSet::new();
        for s in self.stacks.iter().filter(|s| s.selected(q)) {
            for id in &s.frames {
                if let Some(source) = self.frames[*id].source.as_deref() {
                    if source == requested {
                        return Ok(Some(source));
                    }
                    if Path::new(source).ends_with(requested) {
                        candidates.insert(source);
                    }
                }
            }
        }
        if candidates.len() > 1 {
            return Err(Error::Config(
                "Ambiguous --source, use the full recorded path".into(),
            ));
        }
        Ok(candidates.into_iter().next().or(Some(requested)))
    }

    fn stats(&self, q: &Options) -> Result<(u64, BTreeMap<&Frame, Counts>)> {
        let source = self.source(q)?;
        let mut stats = BTreeMap::<&Frame, Counts>::new();
        let mut total = 0;
        for s in self.stacks.iter().filter(|s| s.selected(q)) {
            total += s.count;
            let mut seen = HashSet::new();
            for (i, &id) in s.frames.iter().enumerate() {
                let f = &self.frames[id];
                let index = match q.command.as_str() {
                    "callers" | "callees" => {
                        if f.source.as_deref() != source
                            || f.line != Some(q.number("line", 0) as i32)
                        {
                            continue;
                        }
                        if q.command == "callers" {
                            i.checked_sub(1)
                        } else {
                            Some(i + 1)
                        }
                    }
                    _ => Some(i),
                };
                let Some(&id) = index.and_then(|j| s.frames.get(j)) else {
                    continue;
                };
                let frame = &self.frames[id];
                let row = stats.entry(frame).or_default();
                if seen.insert(frame) {
                    row.inclusive += s.count;
                }
                if index == Some(s.frames.len() - 1) {
                    row.own += s.count;
                }
            }
        }
        Ok((total, stats))
    }

    fn repeats(&self, q: &Options) -> Value {
        let Some(ticks) = &self.timeline else {
            return Value::Null;
        };
        // Consecutive tick indices matter. Missing services and failed
        // observations break a sequence even when the next stack matches.
        let mut streaks = HashMap::new();
        let mut longest = BTreeMap::new();
        for (index, tick) in ticks.iter().enumerate() {
            for &id in &tick.stacks {
                let s = &self.stacks[id];
                if !s.selected(q) {
                    continue;
                }
                let streak = streaks.entry(id).or_insert((0, 0, tick.elapsed_us));
                if streak.0 != index {
                    *streak = (index, 0, tick.elapsed_us);
                }
                streak.0 = index + 1;
                streak.1 += 1u64;
                let best = longest.entry(&s.service).or_insert((0, 0, 0, 0));
                if streak.1 > best.0 {
                    *best = (streak.1, streak.2, tick.elapsed_us, id);
                }
            }
        }
        Value::Array(longest.into_iter().filter(|(_,v)|v.0>1).take(100).map(|(service,(n,start,end,id))|{
            json!({"service":service,"stack_id":id,"consecutive_ticks":n,"first_us":start,"last_us":end,
            "leaf":self.stacks[id].frames.last().map(|&i|&self.frames[i])})
        }).collect())
    }

    pub fn query(&self, q: &Options, after: Option<&Self>) -> Result<Value> {
        if !q.services.is_empty() && self.metadata["skynet"] != true {
            return Err(Error::Config("--service requires a skynet profile".into()));
        }
        let mut data = json!({"metadata":self.metadata,"incomplete":self.metadata["incomplete"]==true,"timeline_truncated":self.timeline_truncated});
        let mut coverage = BTreeMap::new();
        for s in self.stacks.iter().filter(|s| s.selected(q)) {
            if let Some(service) = &s.service {
                // Skynet can register a label after its first observed tick.
                // The handle still identifies one VM across that transition.
                let (display, n) = coverage.entry(&service.handle).or_insert((service, 0u64));
                if display.label == display.handle {
                    *display = service;
                }
                *n += s.count;
            }
        }
        data["service_count"] = json!(coverage.len());
        data["services"]=Value::Array(coverage.into_values().take(100).map(|(s,n)|json!({"service":s,"sampled_stacks":n,
            "tick_coverage_pct":self.metadata["ticks"].as_u64().filter(|&t|t>0).map(|t|100.0*n as f64/t as f64)})).collect());
        if q.command == "timeline" {
            let ticks = self
                .timeline
                .as_ref()
                .ok_or_else(|| Error::Config("Record with --timeline to inspect ticks".into()))?;
            let rows=ticks.iter().map(|t|{
                let mut stacks=Vec::new();
                let mut bytes=0;
                let mut clipped=false;
                for &id in &t.stacks{
                    let stack=&self.stacks[id];
                    if !stack.selected(q){continue;}
                    let frames:Vec<_>=stack.frames.iter().map(|&i|&self.frames[i]).collect();
                    let row=json!({"service":stack.service,"stack_id":id,"frames":frames});
                    bytes+=row.to_string().len();
                    if bytes>q.max_bytes && !stacks.is_empty(){
                        clipped=true;
                        break;
                    }
                    stacks.push(row);
                }
                json!({"elapsed_us":t.elapsed_us,"gap":stacks.is_empty(),"stacks":stacks,"stacks_truncated":clipped})
            });
            return Ok(q.page(data, ticks.len(), rows));
        }
        let (n, stats) = self.stats(q)?;
        data["selected_stacks"] = json!(n);
        if let Some(after) = after {
            let (m, other) = after.stats(q)?;
            if n == 0 || m == 0 {
                return Err(Error::Config("Both profiles need selected stacks".into()));
            }
            data["after_metadata"] = after.metadata.clone();
            data["incomplete"] =
                json!(data["incomplete"] == true || after.metadata["incomplete"] == true);
            data["after_selected_stacks"] = json!(m);
            let mut rows = Vec::new();
            for &f in stats
                .keys()
                .chain(other.keys().filter(|f| !stats.contains_key(*f)))
            {
                // ASLR makes unresolved native addresses meaningless across runs.
                if f.address.is_some() {
                    continue;
                }
                let a = stats.get(f).map_or(0, |c| c.own);
                let b = other.get(f).map_or(0, |c| c.own);
                let delta = 100.0 * (b as f64 / m as f64 - a as f64 / n as f64);
                rows.push((delta, f, a, b));
            }
            rows.sort_by(|a, b| b.0.abs().total_cmp(&a.0.abs()).then(a.1.cmp(b.1)));
            let count = rows.len();
            let changes = rows.into_iter().map(|(delta, f, a, b)| {
                json!({
                    "frame": f,
                    "before_own": a,
                    "after_own": b,
                    "delta_percentage_points": delta
                })
            });
            return Ok(q.page(data, count, changes));
        }
        let mut rows: Vec<_> = stats.into_iter().collect();
        let neighbor = matches!(q.command.as_str(), "callers" | "callees");
        rows.sort_by_key(|(f, c)| {
            (
                std::cmp::Reverse(if neighbor { 0 } else { c.own }),
                std::cmp::Reverse(c.inclusive),
                *f,
            )
        });
        if q.command == "analyze" {
            rows.retain(|(_, c)| c.own > 0);
            data["longest_repeats"] = self.repeats(q);
            data["interpretation"]=json!("Observed leaf locations. Repetition alone cannot establish a stall or message latency.");
        }
        let count = rows.len();
        let items = rows.into_iter().map(|(f, c)| {
            json!({
                "frame": f,
                "own": c.own,
                "inclusive": c.inclusive,
                "own_pct": 100.0*c.own as f64/n as f64,
                "inclusive_pct": 100.0*c.inclusive as f64/n as f64
            })
        });
        Ok(q.page(data, count, items))
    }

    pub fn export(&self, q: &Options, path: &Path, input: &Path) -> Result<()> {
        let mut agg = Aggregator::new();
        for s in self.stacks.iter().filter(|s| s.selected(q)) {
            let mut labels = Vec::new();
            if let Some(service) = &s.service {
                labels.push(StackFrame::root(format!("[service:{}]", service.label)).format());
            }
            labels.extend(s.frames.iter().map(|&i| self.frames[i].label()));
            agg.import_stack(labels, s.count);
        }
        let output = CollapsedOutput::new(&agg);
        let mut buf = Vec::new();
        if path
            .extension()
            .is_some_and(|s| s == "tprof" || s == "tmoon")
        {
            return Err(Error::Config(
                "Export requires an SVG or collapsed text destination".into(),
            ));
        }
        if path.extension().is_some_and(|s| s == "svg") {
            output.write_flamegraph_svg(&mut buf, "tracemoon")?;
        } else {
            output.write(&mut buf)?;
        }
        crate::memory::write_report(
            path,
            input,
            None,
            std::str::from_utf8(&buf).map_err(|_| invalid())?,
        )
    }
}

pub fn run(q: &Options) -> Result<Value> {
    let input = Path::new(q.value("input").ok_or_else(invalid)?);
    let profile = Profile::read(input)?;
    let after = q
        .value("after")
        .map(|s| Profile::read(Path::new(s)))
        .transpose()?;
    let mut data = profile.query(q, after.as_ref())?;
    if let Some(path) = q.value("output") {
        profile.export(q, Path::new(path), input)?;
        data["artifact"] = json!(path);
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(args: &[&str]) -> Options {
        let argv: Vec<_> = ["tracemoon", "--format=json"]
            .iter()
            .chain(args)
            .map(|s| s.to_string())
            .collect();
        crate::config::Config::from_args(&argv).unwrap().options
    }

    fn sample(service: &str, handle: u32, path: &str) -> Vec<StackFrame> {
        let mut root = StackFrame::root(format!("[service:{service}]"));
        root.service_handle = Some(handle);
        let inner = StackFrame::lua_function(path.into(), String::new(), 5);
        vec![
            inner.clone(),
            inner,
            StackFrame::lua_function("main.lua".into(), "main".into(), 17),
            root,
        ]
    }

    fn profile() -> Profile {
        let mut c = Collector::new(&options(&[
            "record",
            "-o",
            "a.tprof",
            "--timeline",
            "--timeline-limit",
            "4",
        ]));
        let a = sample("alpha", 1, "/app/a.lua");
        let b = sample("beta", 2, "/app/b.lua");
        c.observe(250, &[sample(":00000001", 1, "/app/a.lua"), b.clone()]);
        c.observe(500, &[a.clone(), b.clone()]);
        c.observe(800, &[]);
        c.observe(900, &[a.clone(), b.clone()]);
        c.observe(950, &[a, b]);
        c.profile.metadata = json!({"skynet":true,"sampled_stacks":8,"ticks":5});
        c.profile
    }

    #[test]
    fn query_roundtrip_handles_recursion_and_startup_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.tprof");
        profile().write(&path).unwrap();
        let p = Profile::read(&path).unwrap();
        let q = options(&["report", "a", "--service", ":00000001"]);
        let report = p.query(&q, None).unwrap();
        assert_eq!(report["selected_stacks"], 4);
        assert_eq!(report["service_count"], 1);
        assert_eq!(report["services"][0]["service"]["label"], "alpha");
        assert_eq!(report["items"][0]["own"], 4);
        assert_eq!(report["items"][0]["inclusive"], 4);
        let out = dir.path().join("out.txt");
        p.export(&q, &out, &path).unwrap();
        let text = std::fs::read_to_string(&out).unwrap();
        assert!(text.contains("[service:alpha];main.lua:17:main;/app/a.lua:5;/app/a.lua:5 3"));
        assert!(p.export(&q, &path, &path).is_err());
        let q = options(&["callers", "a", "--source", "a.lua", "--line", "5"]);
        let callers = p.query(&q, None).unwrap();
        assert_eq!(callers["total"], 2);
        assert!(callers["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["frame"]["name"] == "main"));
        let q = options(&["callees", "a", "--source", "main.lua", "--line", "17"]);
        assert_eq!(p.query(&q, None).unwrap()["total"], 2);
        let q = options(&["diff", "a", "b"]);
        assert_eq!(
            p.query(&q, Some(&p)).unwrap()["items"][0]["delta_percentage_points"],
            0.0
        );
    }

    #[test]
    fn simultaneous_samples_and_gaps_are_preserved() {
        let p = profile();
        let timeline = p.query(&options(&["timeline", "a"]), None).unwrap();
        assert_eq!(timeline["items"][0]["stacks"].as_array().unwrap().len(), 2);
        assert_eq!(timeline["items"][2]["gap"], true);
        assert_eq!(timeline["timeline_truncated"], true);
        assert_eq!(timeline["total"], 4);
        let analysis = p.query(&options(&["analyze", "a"]), None).unwrap();
        assert_eq!(analysis["longest_repeats"][0]["consecutive_ticks"], 2);
        assert_eq!(analysis["longest_repeats"][0]["last_us"], 500);
    }

    #[test]
    fn malformed_ids_and_ambiguous_source_are_rejected() {
        let mut p = profile();
        p.frames.push(Frame::from_frame(&StackFrame::lua_function(
            "/other/a.lua".into(),
            String::new(),
            5,
        )));
        p.stacks[0].frames.push(p.frames.len() - 1);
        let q = options(&["callers", "a", "--source", "a.lua", "--line", "5"]);
        assert!(p.query(&q, None).is_err());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.tprof");
        p.stacks[0].frames.push(9000);
        p.write(&path).unwrap();
        assert!(Profile::read(&path).is_err());
    }

    #[test]
    fn page_budget_preserves_cursor_and_literal_chunk_privacy() {
        let mut f = StackFrame::lua_function("sensitive".into(), String::new(), 1);
        f.literal_source = true;
        let stacks = vec![vec![f]; 20];
        let q = options(&["dump", "-p", "1", "--max-output-bytes", "1024"]);
        let doc = crate::agent::bounded(
            crate::agent::response("dump", Ok(dump(&q, json!({}), &stacks))),
            q.max_bytes,
        );
        assert!(doc.to_string().len() < 1024);
        assert!(!doc.to_string().contains("sensitive"));
        assert_eq!(doc["data"]["truncated"], true);
        assert_eq!(doc["data"]["returned"], doc["data"]["next_offset"]);
    }
}
