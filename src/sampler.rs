//! Sampling coordinator for Lua profiling

use crate::cpu::Collector;
use serde_json::{json, Value};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use log::{debug, info, warn};
use remoteprocess::Pid;

use crate::config::{Config, RunMode};
use crate::error::{Result, TracemoonError};
use crate::lua::{LuaLayout, LuaVersion, StackFrame, StackWalker};
use crate::output::{Aggregator, CollapsedOutput};
use crate::process::{
    create_reader, detect_lua_version, process_exists, LuaStateDiscovery, NativeUnwinder,
    ProcessMemoryReader, SkynetDiscovery, SpawnedChild,
};
use crate::symbols::SymbolResolver;

/// While the Lua version is still unconfirmed, re-run detection at most this often. Each
/// detection pass reads the target's mapped binaries from disk, so it must not run per tick.
const VERSION_REDETECT_INTERVAL: Duration = Duration::from_millis(500);

/// Profiling target: attach to an existing PID, or a child we spawned and control.
pub enum Target {
    /// Attach to an already-running process.
    Attach(Pid),
    /// A child process spawned by tracemoon (held at exec until sampling starts).
    Spawn(SpawnedChild),
}

impl Target {
    fn pid(&self) -> Pid {
        match self {
            Target::Attach(pid) => *pid,
            Target::Spawn(child) => child.pid(),
        }
    }
}

/// Sampling mode: a single plain-Lua VM, or a skynet process with many VMs.
enum Mode {
    /// Single VM (plain Lua). The lua_State address is discovered lazily (0 = not yet
    /// found) so spawn mode can start before the Lua VM is initialized.
    Single(SingleVm),
    /// Skynet multi-VM; re-enumerated each tick from the `H` global.
    Skynet { h_addr: usize },
}

#[derive(Default)]
struct SingleVm {
    addr: Cell<usize>,
    failures: Cell<u8>,
    retry_after: Cell<Option<Instant>>,
}

impl SingleVm {
    fn walk(
        &self,
        now: Instant,
        discover: impl FnOnce() -> Result<Option<(usize, Vec<StackFrame>)>>,
        walk_cached: impl FnOnce(usize) -> Result<Vec<StackFrame>>,
    ) -> Result<Option<Vec<StackFrame>>> {
        let addr = self.addr.get();
        if addr == 0 {
            if self.retry_after.get().is_some_and(|t| now < t) {
                return Ok(None);
            }
            // Keep startup eager. After losing a known VM, limit repeated
            // full scans while an embedding application has no interpreter.
            if self.retry_after.get().is_some() {
                self.retry_after.set(Some(now + Duration::from_millis(500)));
            }
            let Some((addr, frames)) = discover()? else {
                return Ok(None);
            };
            info!("single-VM mode: lua_State at 0x{addr:x}");
            self.addr.set(addr);
            self.retry_after.set(None);
            return Ok(Some(frames));
        }

        let result = walk_cached(addr);
        // An empty stack can be an idle VM. A single torn read is normal.
        if matches!(
            result,
            Err(TracemoonError::InvalidLuaState { .. }
                | TracemoonError::MemoryRead { .. }
                | TracemoonError::CallInfoLoop { .. })
        ) {
            self.failures.set(self.failures.get() + 1);
            if self.failures.get() >= 3 {
                warn!("Lost lua_State at 0x{addr:x}, restarting discovery");
                self.addr.set(0);
                self.failures.set(0);
                self.retry_after.set(Some(now));
            }
        } else {
            self.failures.set(0);
        }
        result.map(Some)
    }
}

/// Main sampler coordinator
pub struct Sampler {
    target: Target,
    config: Config,
    reader: Box<dyn ProcessMemoryReader>,
    /// Memory layout of the target's Lua version.
    ///
    /// A `Cell` because the version may only be confirmable *after* sampling starts: in
    /// spawn mode the child is frozen at `execve`, so a dynamically linked Lua is not
    /// mapped yet and detection has nothing to read. Until a VM walks successfully we keep
    /// re-detecting; after that — or when `--lua-version` was given — the layout is fixed.
    layout: Cell<LuaLayout>,
    /// True when `layout` must not be re-detected or replaced.
    layout_fixed: Cell<bool>,
    /// Throttles [`Sampler::refresh_layout`].
    last_detect: Cell<Option<Instant>>,
    mode: Mode,
    /// Native C-stack unwinder (single-VM mode only; `None` in skynet mode or on
    /// unsupported platforms). Reused across ticks to avoid rebuilding the unwind state.
    native_unwinder: Option<NativeUnwinder>,
    symbol_resolver: SymbolResolver,
    aggregator: Aggregator,
    collector: Option<Collector>,
    running: Arc<AtomicBool>,
    start_time: Instant,
    started_at: SystemTime,
    elapsed: Duration,
}

impl Sampler {
    /// Create a new sampler for the given target (attach or spawned child).
    pub fn new(target: Target, config: Config) -> Result<Self> {
        let pid = target.pid();
        info!("Creating sampler for process {}", pid);

        // Create memory reader
        let reader = create_reader(pid)?;

        // Pick the Lua layout: explicit override, else auto-detect. Detection may
        // legitimately fail here (spawn mode stops the child before the loader runs), in
        // which case we start from 5.4 and keep re-detecting until a VM confirms it.
        let (mut layout, layout_fixed) = match config.lua_version {
            Some(v) => (LuaLayout::for_version(v), true),
            None => match detect_lua_version(pid) {
                Some(v) => (LuaLayout::for_version(v), true),
                None => {
                    warn!("Lua version not detectable yet; assuming 5.4 until a VM is found");
                    (LuaLayout::for_version(LuaVersion::Lua54), false)
                }
            },
        };
        info!("Using Lua {} memory layout", layout.version);

        // Choose mode: skynet multi-VM if the `H` symbol resolves, else single.
        // Single-VM discovery is deferred to the first sample tick (the lua_State may not
        // exist yet in spawn mode, where the child is frozen at exec).
        let mode = if let Some(h_addr) = SkynetDiscovery::resolve_h(pid) {
            info!("skynet mode: H global at 0x{:x}", h_addr);
            Mode::Skynet { h_addr }
        } else {
            info!("single-VM mode: lua_State will be discovered on first sample");
            Mode::Single(SingleVm::default())
        };
        if matches!(mode, Mode::Skynet { .. }) {
            layout = LuaLayout::for_skynet(layout.version);
        }
        if !config.services.is_empty() && matches!(mode, Mode::Single(_)) {
            return Err(TracemoonError::Config(
                "--service requires a skynet target (H symbol must be resolvable)".into(),
            ));
        }

        // Native C-stack unwinder is meaningful only for a single VM: a ptrace register
        // snapshot maps to one worker thread, not to a specific skynet service.
        let native_unwinder = match &mode {
            Mode::Single(_) => NativeUnwinder::new(pid),
            Mode::Skynet { .. } => None,
        };

        // Create symbol resolver
        let symbol_resolver = SymbolResolver::new(pid);
        symbol_resolver.preload();

        let collector = (config.options.json
            || config
                .output_file
                .as_deref()
                .is_some_and(|p| p.ends_with(".tprof")))
        .then(|| Collector::new(&config.options));
        Ok(Self {
            collector,
            target,
            config,
            reader,
            layout: Cell::new(layout),
            layout_fixed: Cell::new(layout_fixed),
            last_detect: Cell::new(None),
            mode,
            native_unwinder,
            symbol_resolver,
            aggregator: Aggregator::new(),
            running: Arc::new(AtomicBool::new(true)),
            start_time: Instant::now(),
            started_at: SystemTime::now(),
            elapsed: Duration::ZERO,
        })
    }

    fn pid(&self) -> Pid {
        self.target.pid()
    }

    /// Get a handle to stop the sampler
    pub fn get_stop_handle(&self) -> Arc<AtomicBool> {
        self.running.clone()
    }

    /// Run the sampling loop
    pub fn run(&mut self) -> Result<()> {
        self.start_time = Instant::now();
        self.started_at = SystemTime::now();
        let result = self.run_inner();
        // Freeze the duration before child cleanup and output IO add unrelated time.
        self.elapsed = self.start_time.elapsed();
        let meta = self.metadata(result.is_err());
        if let Some(c) = &mut self.collector {
            c.profile.metadata = meta;
        }
        result
    }

    fn run_inner(&mut self) -> Result<()> {
        info!(
            "Starting sampling at {} Hz for {} seconds",
            self.config.sample_rate,
            if self.config.duration == 0 {
                "unlimited".to_string()
            } else {
                self.config.duration.to_string()
            }
        );

        // For spawned children: resume the child right before sampling begins, so we
        // capture from the very start of its execution.
        if let Target::Spawn(child) = &self.target {
            child.resume()?;
        }

        let sample_interval = Duration::from_secs_f64(1.0 / self.config.sample_rate as f64);
        let mut duration_limit = if self.config.duration > 0 {
            Some(Duration::from_secs(self.config.duration))
        } else {
            None
        };

        if self.config.options.flag("timeout-ms") {
            let timeout =
                Duration::from_millis(self.config.options.number("timeout-ms", 1500) as u64);
            duration_limit = Some(duration_limit.map_or(timeout, |d| d.min(timeout)));
        }

        // Live `top` view refreshes on this cadence.
        let render_interval = Duration::from_secs(1);
        let mut last_render: Option<Instant> = None;

        while self.running.load(Ordering::Relaxed) {
            let sample_start = Instant::now();

            // Check duration limit
            if let Some(limit) = duration_limit {
                if self.start_time.elapsed() >= limit {
                    info!("Duration limit reached");
                    break;
                }
            }

            // For spawned children: stop if the child has exited on its own.
            if let Target::Spawn(child) = &self.target {
                if child.has_exited() {
                    info!("Spawned child exited");
                    break;
                }
            }

            // Attach mode has no waitpid to lean on: the default duration is unlimited, so
            // a target that exits must be noticed explicitly or the loop spins forever on
            // failed reads. (The reader cannot report it — it only maps a pid to a handle.)
            if let Target::Attach(pid) = &self.target {
                if !process_exists(*pid) {
                    info!("Target process exited");
                    break;
                }
            }

            // Take a sample
            match self.sample() {
                Ok(stacks) => {
                    if let Some(c) = &mut self.collector {
                        c.observe(
                            sample_start.duration_since(self.start_time).as_micros() as u64,
                            &stacks,
                        );
                    }
                    self.aggregator.add_tick(stacks);
                }
                Err(TracemoonError::ProcessExited) => {
                    warn!("Target process exited");
                    break;
                }
                Err(e) => {
                    // A single failed sample is normal: we read a running process without
                    // stopping it, so torn reads happen. Keep going.
                    debug!("Sample failed: {:?}", e);
                    if let Some(c) = &mut self.collector {
                        c.observe(
                            sample_start.duration_since(self.start_time).as_micros() as u64,
                            &[],
                        );
                    }
                    self.aggregator.add_failed();
                }
            }

            // Live `top` rendering.
            if !self.config.options.json
                && self.config.mode == RunMode::Top
                && last_render.is_none_or(|t| t.elapsed() >= render_interval)
            {
                self.render_top();
                last_render = Some(Instant::now());
            }

            // Sleep until next sample
            let elapsed = sample_start.elapsed();
            if elapsed < sample_interval {
                let wait = sample_interval - elapsed;
                thread::sleep(duration_limit.map_or(wait, |d| {
                    wait.min(d.saturating_sub(self.start_time.elapsed()))
                }));
            }
        }

        info!("Sampling complete");
        Ok(())
    }

    /// Clear the terminal and redraw the live top-functions view.
    fn render_top(&self) {
        use std::io::Write;
        let screen = crate::output::top::render(
            &self.aggregator,
            &self.target_label(),
            self.start_time.elapsed().as_secs_f64(),
            30,
        );
        let stdout = std::io::stdout();
        let mut handle = stdout.lock();
        // \x1b[2J clears the screen, \x1b[H moves the cursor home.
        let _ = write!(handle, "\x1b[2J\x1b[H{}", screen);
        let _ = handle.flush();
    }

    /// Take a single snapshot of the current stack(s) (for `dump`).
    pub fn capture_stacks(&self) -> Result<Vec<Vec<StackFrame>>> {
        self.sample()
    }

    /// Human-readable target label for output headers/titles.
    fn target_label(&self) -> String {
        match &self.target {
            Target::Spawn(_) => self
                .config
                .command
                .as_ref()
                .and_then(|argv| argv.first())
                .map(|c| c.rsplit('/').next().unwrap_or(c.as_str()).to_string())
                .unwrap_or_else(|| format!("PID {}", self.pid())),
            Target::Attach(pid) => format!("PID {}", pid),
        }
    }

    /// Terminate the spawned child, if any. No-op in attach mode.
    fn terminate_child(&self) {
        if let Target::Spawn(child) = &self.target {
            child.terminate();
        }
    }

    /// Take a single sample, returning zero or more stacks to aggregate.
    ///
    /// An empty vector means "nothing usable this tick" (typically: the VM does not exist
    /// yet, in spawn mode); a non-empty vector may still hold empty stacks when the walk
    /// itself produced no frames.
    fn sample(&self) -> Result<Vec<Vec<StackFrame>>> {
        self.refresh_layout();
        let layout = self.layout.get();
        match &self.mode {
            Mode::Single(vm) => {
                let frames = vm.walk(
                    Instant::now(),
                    || {
                        LuaStateDiscovery::new(self.reader.as_ref(), &layout, self.pid())
                            .find_first()
                    },
                    |addr| StackWalker::new(self.reader.as_ref(), &layout).walk(addr),
                )?;
                let Some(frames) = frames else {
                    return Ok(Vec::new());
                };
                self.layout_fixed.set(true);
                Ok(vec![self.merge_native(frames)])
            }
            Mode::Skynet { h_addr } => {
                let stacks = self.sample_skynet(*h_addr)?;
                if !stacks.is_empty() {
                    self.layout_fixed.set(true);
                }
                Ok(stacks)
            }
        }
    }

    /// Re-detect the target's Lua version while the layout is still unconfirmed.
    ///
    /// Exec-stop spawn profiling begins before `ld.so` maps the interpreter, so a
    /// dynamically linked Lua is invisible to [`detect_lua_version`] at construction. This
    /// is what keeps such a target from being profiled with 5.4 offsets forever.
    fn refresh_layout(&self) {
        if self.layout_fixed.get() {
            return;
        }

        let now = Instant::now();
        let due = self
            .last_detect
            .get()
            .is_none_or(|last| now.duration_since(last) >= VERSION_REDETECT_INTERVAL);
        if !due {
            return;
        }
        self.last_detect.set(Some(now));

        if let Some(version) = detect_lua_version(self.pid()) {
            let detected = if matches!(self.mode, Mode::Skynet { .. }) {
                LuaLayout::for_skynet(version)
            } else {
                LuaLayout::for_version(version)
            };
            if detected.version != self.layout.get().version {
                info!(
                    "Detected Lua {} after start-up; switching memory layout",
                    version
                );
                self.layout.set(detected);
            }
        }
    }

    /// Merge native context into the already sampled single-VM Lua stack.
    fn merge_native(&self, mut lua_frames: Vec<StackFrame>) -> Vec<StackFrame> {
        // Resolve C function symbols for Lua frames
        for frame in &mut lua_frames {
            if frame.is_c && frame.name.is_empty() && frame.func_addr != 0 {
                if let Some(name) = self.symbol_resolver.resolve_c_function(frame.func_addr) {
                    frame.name = name;
                }
            }
        }

        // Get native (C) stack frames from the reusable unwinder (best-effort).
        let native_frames = self
            .native_unwinder
            .as_ref()
            .map(|u| u.frames(self.reader.as_ref()))
            .unwrap_or_default();
        let native_stack_frames: Vec<StackFrame> = native_frames
            .iter()
            .map(|nf| {
                let name = self
                    .symbol_resolver
                    .resolve_c_function(nf.ip)
                    .unwrap_or_default();
                StackFrame::c_function(name, nf.ip)
            })
            .collect();

        // Merge into one deepest-first stack (current frame at index 0, as the aggregator
        // expects): the Lua frames sit on top, the native C interpreter chain
        // (luaV_execute → … → main → _libc_start_main) below. Both sources are already
        // innermost-first, so we append the native chain after the Lua frames without
        // reversing. Unnamed C frames are dropped when a native chain is present to avoid
        // duplicating the interpreter's own C frames that also show up on the Lua CallInfo.
        let mut merged = Vec::new();
        for frame in lua_frames {
            if frame.is_c && frame.name.is_empty() && !native_stack_frames.is_empty() {
                continue;
            }
            merged.push(frame);
        }
        for frame in native_stack_frames {
            if frame.name.is_empty() {
                continue;
            }
            merged.push(frame);
        }

        merged
    }

    /// Sample all skynet VMs. Each service becomes its own stack with a
    /// `[service:name]` root frame. Native merging is skipped: a ptrace
    /// register snapshot maps to one worker thread, not to a specific VM.
    fn sample_skynet(&self, h_addr: usize) -> Result<Vec<Vec<StackFrame>>> {
        let layout = self.layout.get();
        let disc = SkynetDiscovery::new(self.reader.as_ref(), &layout, h_addr);
        let vms = disc.enumerate(|message| {
            debug!("{message}");
            Ok(())
        })?;

        let walker = StackWalker::new(self.reader.as_ref(), &layout);
        let mut stacks = Vec::new();

        for vm in vms {
            if !service_selected(&self.config.services, &vm.label, vm.handle) {
                continue;
            }
            let mut lua_frames = match walker.walk(vm.lua_state_addr) {
                // A synthetic service root alone must not turn a failed walk into a
                // successful tick, especially when filtering to a single service.
                Ok(f) if f.is_empty() => continue,
                Ok(f) => f,
                Err(e) => {
                    debug!(
                        "walk failed for {} @ 0x{:x}: {:?}",
                        vm.label, vm.lua_state_addr, e
                    );
                    continue;
                }
            };

            for frame in &mut lua_frames {
                if frame.is_c && frame.name.is_empty() && frame.func_addr != 0 {
                    if let Some(name) = self.symbol_resolver.resolve_c_function(frame.func_addr) {
                        frame.name = name;
                    }
                }
            }

            // Prepend a synthetic per-service root frame.
            let mut stack = Vec::with_capacity(lua_frames.len() + 1);
            stack.extend(lua_frames);
            let mut root = StackFrame::root(format!("[service:{}]", vm.label));
            root.service_handle = Some(vm.handle);
            stack.push(root);
            stacks.push(stack);
        }

        Ok(stacks)
    }

    fn metadata(&self, incomplete: bool) -> Value {
        let agg = &self.aggregator;
        let secs = self.elapsed.as_secs_f64();
        let mut warnings = Vec::new();
        if agg.sampled_stacks() == 0 {
            warnings.push("NO_STACKS");
        }
        if agg.success_rate() < 90.0 {
            warnings.push("LOW_TICK_COVERAGE");
        }
        if !self.layout_fixed.get() {
            warnings.push("UNCONFIRMED_LAYOUT");
        }
        if self
            .collector
            .as_ref()
            .is_some_and(|c| c.profile.truncated())
        {
            warnings.push("TIMELINE_TRUNCATED");
        }
        json!({"pid":self.pid(),"spawned":matches!(self.target,Target::Spawn(_)),
            "service_selectors":self.config.services,"os":std::env::consts::OS,"arch":std::env::consts::ARCH,
            "skynet":matches!(self.mode,Mode::Skynet{..}),"lua_version":self.layout.get().version.as_str(),
            "tool_version":env!("CARGO_PKG_VERSION"),"layout_confirmed":self.layout_fixed.get(),"incomplete":incomplete,
            "started_at_unix_secs":self.started_at.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_secs_f64(),
            "elapsed_secs":secs,"requested_hz":self.config.sample_rate,
            "effective_hz":(secs>0.0).then(||agg.total_ticks() as f64/secs),
            "ticks":agg.total_ticks(),"failed_ticks":agg.failed_ticks(),"sampled_stacks":agg.sampled_stacks(),
            "success_pct":(agg.total_ticks()>0).then(||agg.success_rate()),"warnings":warnings})
    }

    fn finish(&self, run: Result<()>) -> Result<Value> {
        let recording = self.config.mode == RunMode::Record;
        let output = if recording {
            self.generate_output()
        } else {
            Ok(())
        };
        let saved = recording && output.is_ok();
        let result = finish_record(run, output);
        if !self.config.options.json {
            return result.map(|_| Value::Null);
        }
        let mut data = self
            .collector
            .as_ref()
            .ok_or_else(|| TracemoonError::Other("Missing profile".into()))?
            .profile
            .query(&self.config.options, None)?;
        if saved {
            data["artifact"] = json!(self.config.output_file);
        }
        let result = result.and_then(|_| {
            if self.aggregator.sampled_stacks() == 0 {
                Err(TracemoonError::LuaStateNotFound)
            } else {
                Ok(())
            }
        });
        match result {
            Err(e) => Err(TracemoonError::Partial {
                data: Box::new(data),
                source: Box::new(e),
            }),
            Ok(()) => Ok(data),
        }
    }

    /// Generate output
    pub fn generate_output(&self) -> Result<()> {
        let duration = self.elapsed.as_secs_f64();
        let output = CollapsedOutput::new(&self.aggregator);

        let output_path = self.config.output_file.as_deref().unwrap_or("profile.txt");

        if output_path.ends_with(".tprof") {
            self.collector
                .as_ref()
                .ok_or_else(|| TracemoonError::Other("Missing profile".into()))?
                .profile
                .write(std::path::Path::new(output_path))?;
        } else if output_path.ends_with(".svg") {
            let title = format!("tracemoon - {} ({:.1}s)", self.target_label(), duration);
            output
                .write_flamegraph_file(output_path, &title)
                .map_err(TracemoonError::Io)?;
            info!("Flamegraph SVG written to {}", output_path);
        } else {
            output.write_file(output_path).map_err(TracemoonError::Io)?;
            info!("Output written to {}", output_path);
        }

        crate::output::metadata::ProfileMetadata {
            config: &self.config,
            pid: self.pid(),
            lua_version: self.layout.get().version,
            layout_confirmed: self.layout_fixed.get(),
            started_at: self.started_at,
            elapsed: self.elapsed,
            aggregator: &self.aggregator,
        }
        .write(&format!("{}.meta.json", output_path))?;

        if !self.config.options.quiet && !self.config.options.json {
            output
                .write_stats_stderr(duration)
                .map_err(TracemoonError::Io)?;
        }

        Ok(())
    }
}

/// Run the profiler by attaching to an existing PID.
pub fn run_profiler(pid: Pid, config: Config) -> Result<Value> {
    let mut sampler = Sampler::new(Target::Attach(pid), config)?;

    // Setup Ctrl+C handler
    let running = sampler.get_stop_handle();
    ctrlc_setup(running)?;

    // Run sampling loop
    let run_result = sampler.run();
    sampler.finish(run_result)
}

/// Run the profiler by spawning a child process and profiling from its start.
pub fn run_profiler_spawn(argv: Vec<String>, mut config: Config) -> Result<Value> {
    let child = SpawnedChild::spawn(&argv, config.options.json)?;
    config.command = Some(argv);

    let mut sampler = Sampler::new(Target::Spawn(child), config)?;

    // Setup Ctrl+C handler
    let running = sampler.get_stop_handle();
    ctrlc_setup(running)?;

    // Run sampling loop (resumes the child, samples, stops on exit/duration/Ctrl+C)
    let run_result = sampler.run();

    // Terminate the child if it's still alive, regardless of how sampling ended.
    if let Target::Spawn(child) = &sampler.target {
        child.terminate();
    }

    sampler.finish(run_result)
}

fn service_selected(selectors: &[String], label: &str, handle: u32) -> bool {
    selectors.is_empty()
        || selectors
            .iter()
            .any(|s| s == label || s == &format!(":{:08x}", handle))
}

// Always attempt output, but preserve the original failure if both operations fail.
fn finish_record(run: Result<()>, output: Result<()>) -> Result<()> {
    match (run, output) {
        (Err(error), output) => {
            if let Err(output_error) = output {
                warn!("Could not save partial profile: {}", output_error);
            }
            Err(error)
        }
        (Ok(()), output) => output,
    }
}

/// Build a sampler for either an attach PID or a spawned command.
fn build_target(
    pid: Option<Pid>,
    argv: Option<Vec<String>>,
    isolate: bool,
) -> Result<(Target, Option<Vec<String>>)> {
    match (pid, argv) {
        (Some(pid), None) => Ok((Target::Attach(pid), None)),
        (None, Some(argv)) => {
            let child = SpawnedChild::spawn(&argv, isolate)?;
            Ok((Target::Spawn(child), Some(argv)))
        }
        (Some(_), Some(_)) => Err(TracemoonError::Config(
            "Specify either -p <PID> to attach or a command after -- to spawn, not both."
                .to_string(),
        )),
        (None, None) => Err(TracemoonError::Config(
            "No target specified. Use -p <PID> to attach, or -- <command> to spawn.".to_string(),
        )),
    }
}

/// Print a one-shot snapshot of the current stack(s) and exit (`dump` mode).
pub fn run_dump(pid: Option<Pid>, argv: Option<Vec<String>>, mut config: Config) -> Result<Value> {
    let (target, spawned_argv) = build_target(pid, argv, config.options.json)?;
    if let Some(argv) = spawned_argv {
        config.command = Some(argv);
    }

    let sampler = Sampler::new(target, config)?;

    // For a spawned child, let it run so it has a stack to snapshot.
    if let Target::Spawn(child) = &sampler.target {
        child.resume()?;
    }

    // Retry until we get a non-empty snapshot or the deadline passes (spawned VMs and lazy
    // single-VM discovery may need a few ticks to warm up).
    let deadline = Instant::now()
        + Duration::from_millis(sampler.config.options.number("timeout-ms", 1500) as u64);
    let mut stacks = Vec::new();
    loop {
        if let Ok(s) = sampler.capture_stacks() {
            if !s.is_empty() {
                stacks = s;
                break;
            }
        }
        if Instant::now() >= deadline {
            break;
        }
        if let Target::Spawn(child) = &sampler.target {
            if child.has_exited() {
                break;
            }
        }
        thread::sleep(
            Duration::from_millis(50).min(deadline.saturating_duration_since(Instant::now())),
        );
    }

    sampler.terminate_child();

    // An empty snapshot means no lua_State was ever found: report the actionable error
    // instead of printing an empty (and misleadingly successful) dump.
    if stacks.is_empty() {
        return Err(TracemoonError::LuaStateNotFound);
    }

    if sampler.config.options.json {
        let meta = json!({"pid":sampler.pid(),"lua_version":sampler.layout.get().version.as_str(),"layout_confirmed":sampler.layout_fixed.get(),"skynet":matches!(sampler.mode,Mode::Skynet{..}),"stack_order":"root_to_leaf"});
        return Ok(crate::cpu::dump(&sampler.config.options, meta, &stacks));
    }
    let out = crate::output::dump::format(&stacks, &sampler.target_label(), sampler.pid());
    print!("{}", out);

    Ok(Value::Null)
}

/// Live-updating terminal view of the hottest functions (`top` mode).
pub fn run_top(pid: Option<Pid>, argv: Option<Vec<String>>, mut config: Config) -> Result<Value> {
    let (target, spawned_argv) = build_target(pid, argv, config.options.json)?;
    if let Some(argv) = spawned_argv {
        config.command = Some(argv);
    }

    let mut sampler = Sampler::new(target, config)?;

    let running = sampler.get_stop_handle();
    ctrlc_setup(running)?;

    // run() drives the live rendering for Top mode; resumes/stops the child as needed.
    let run_result = sampler.run();

    sampler.terminate_child();

    if !sampler.config.options.json {
        sampler.render_top();
    }
    sampler.finish(run_result)
}

/// Setup Ctrl+C signal handler
fn ctrlc_setup(running: Arc<AtomicBool>) -> Result<()> {
    ctrlc::set_handler(move || {
        info!("Received Ctrl+C, stopping...");
        running.store(false, Ordering::Relaxed);
    })
    .map_err(|e| TracemoonError::Other(format!("Failed to set signal handler: {}", e)))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_vm_retries_with_backoff_and_recovers() {
        let vm = SingleVm::default();
        let now = Instant::now();
        let found = |addr| Ok(Some((addr, vec![StackFrame::root("sample".into())])));
        let fail = |addr| Err(TracemoonError::InvalidLuaState { addr });
        vm.walk(now, || found(0x1000), |_| unreachable!()).unwrap();
        assert!(vm.walk(now, || unreachable!(), fail).is_err());
        vm.walk(now, || unreachable!(), |_| Ok(vec![])).unwrap();
        for _ in 0..3 {
            assert!(vm.walk(now, || unreachable!(), fail).is_err());
        }
        assert!(vm
            .walk(now, || Ok(None), |_| unreachable!())
            .unwrap()
            .is_none());
        assert!(vm
            .walk(now, || unreachable!(), |_| unreachable!())
            .unwrap()
            .is_none());
        vm.walk(
            now + Duration::from_secs(1),
            || found(0x2000),
            |_| unreachable!(),
        )
        .unwrap();
        assert_eq!(vm.addr.get(), 0x2000);
    }

    #[test]
    fn service_selection_is_exact_and_accepts_named_service_handles() {
        assert!(service_selected(&[], ".logger", 0x1000012));
        assert!(service_selected(&[".logger".into()], ".logger", 0x1000012));
        assert!(service_selected(
            &[":01000012".into()],
            ".logger",
            0x1000012
        ));
        assert!(!service_selected(&["logger".into()], ".logger", 0x1000012));
    }

    #[test]
    fn output_failure_does_not_hide_sampling_failure() {
        let run = Err(TracemoonError::ProcessExited);
        let output = Err(TracemoonError::Other("disk full".into()));
        assert!(matches!(
            finish_record(run, output),
            Err(TracemoonError::ProcessExited)
        ));
        assert!(finish_record(Ok(()), Err(TracemoonError::Other("disk full".into()))).is_err());
    }
}
