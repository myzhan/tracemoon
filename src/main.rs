//! tracemoon - A sampling profiler for Lua (5.4 / 5.5)
//!
//! Similar to py-spy, tracemoon attaches to a running Lua process and
//! samples the call stack periodically to generate a profile. It supports
//! plain single-VM Lua as well as skynet processes hosting many Lua VMs.

#[macro_use]
extern crate log;

mod agent;
mod config;
mod cpu;
mod diagnostics;
mod error;
mod lua;
mod mcp;
mod memory;
mod output;
mod process;
mod sampler;
mod symbols;

use serde_json::Value;
use std::process::ExitCode;

use config::{Config, RunMode};
use error::TracemoonError;
use sampler::{run_dump, run_profiler, run_profiler_spawn, run_top};

fn check_permissions() {
    #[cfg(target_os = "macos")]
    {
        if unsafe { libc::geteuid() } != 0 {
            eprintln!("Warning: tracemoon may require root privileges on macOS.");
            eprintln!("If you encounter permission errors, try running with sudo.");
            eprintln!();
        }
    }

    #[cfg(target_os = "linux")]
    {
        // Check if we can ptrace
        let status = std::fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope");
        if let Ok(scope) = status {
            let scope = scope.trim();
            if scope != "0" {
                eprintln!("Warning: ptrace_scope is set to {} (restricted).", scope);
                eprintln!("You may need to run with sudo or set ptrace_scope to 0:");
                eprintln!("  sudo sysctl kernel.yama.ptrace_scope=0");
                eprintln!();
            }
        }
    }
}

fn run(config: Config) -> error::Result<Value> {
    if !config.options.json
        && !config.options.quiet
        && config.mode != RunMode::Query
        && !matches!(config.memory, Some(memory::MemoryCommand::Report { .. }))
    {
        check_permissions();
    }
    if let Some(pid) = config.pid {
        if config.command.is_none() && !process::process_exists(pid) {
            return Err(TracemoonError::ProcessNotFound { pid });
        }
        #[cfg(target_os = "linux")]
        if config.command.is_none() && config.options.json {
            diagnostics::check_access(pid)?;
        }
    }
    // dump/top validate the target internally (via build_target); record keeps its
    // existing attach-vs-spawn split so spawn owns the child lifecycle.
    match config.mode {
        RunMode::Query => {
            return match config.options.command.as_str() {
                "ps" | "doctor" | "services" => diagnostics::run(&config.options),
                "mcp" => mcp::serve(&config.options),
                _ => cpu::run(&config.options),
            }
        }
        RunMode::Memory => {
            return memory::run_with(
                config.memory.expect("memory CLI configuration"),
                &config.options,
            )
        }
        RunMode::Dump => return run_dump(config.pid, config.command.clone(), config),
        RunMode::Top => return run_top(config.pid, config.command.clone(), config),
        RunMode::Record => {}
    }

    match (config.pid, config.command.clone()) {
        (Some(_), Some(_)) => Err(TracemoonError::Config(
            "Specify either -p <PID> to attach or a command after -- to spawn, not both."
                .to_string(),
        )),
        (Some(pid), None) => {
            info!("Starting profiler for PID {}", pid);
            run_profiler(pid, config)
        }
        (None, Some(argv)) => {
            info!("Spawning target for profiling");
            run_profiler_spawn(argv, config)
        }
        (None, None) => Err(TracemoonError::Config(
            "No target specified. Use -p <PID> to attach, or -- <command> to spawn.".to_string(),
        )),
    }
}

fn emit(command: &str, result: error::Result<Value>, limit: usize) -> ExitCode {
    let doc = agent::bounded(agent::response(command, result), limit);
    println!("{doc}");
    if doc["ok"] == true {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args().collect();
    let flags = &args[..args.iter().position(|s| s == "--").unwrap_or(args.len())];
    let requested = flags.windows(2).any(|w| w == ["--format", "json"])
        || flags.iter().any(|s| s == "--format=json");
    let config = match Config::from_args(&args) {
        Ok(c) => c,
        Err(e) if requested && e.use_stderr() => {
            return emit("cli", Err(TracemoonError::Config(e.to_string())), 0)
        }
        Err(e) => e.exit(),
    };
    let q = config.options.clone();
    if !q.quiet {
        env_logger::builder()
            .format_timestamp_millis()
            .filter_level(if q.json {
                log::LevelFilter::Warn
            } else {
                log::LevelFilter::Info
            })
            .parse_default_env()
            .init();
    }
    let result = run(config);
    if q.json && q.command != "mcp" {
        return emit(&q.command, result, q.max_bytes);
    }
    match result {
        Ok(value) => {
            if !value.is_null() {
                println!("{value:#}");
            }
            ExitCode::SUCCESS
        }
        Err(TracemoonError::PermissionDenied { pid }) => {
            eprintln!("Error: Permission denied accessing process {}.", pid);
            eprintln!();
            #[cfg(target_os = "macos")]
            eprintln!("On macOS, try running with sudo:");
            #[cfg(target_os = "linux")]
            eprintln!("On Linux, try running with sudo or adjust ptrace_scope:");
            eprintln!("  sudo tracemoon record -p {}", pid);
            ExitCode::from(1)
        }
        Err(TracemoonError::ProcessNotFound { pid }) => {
            eprintln!("Error: Process {} not found.", pid);
            eprintln!("Make sure the PID is correct and the process is running.");
            ExitCode::from(2)
        }
        Err(TracemoonError::LuaStateNotFound) => {
            eprintln!("Error: Could not find lua_State in the target process.");
            eprintln!();
            eprintln!("Possible causes:");
            eprintln!("  - The process is not running Lua");
            eprintln!("  - Lua is not currently active (no Lua code running)");
            eprintln!("  - The Lua version is not supported (only Lua 5.4 / 5.5 are supported)");
            eprintln!("  - Debug symbols are stripped and lua_State cannot be located");
            ExitCode::from(3)
        }
        Err(TracemoonError::ProcessExited) => {
            eprintln!("Note: Target process exited during profiling.");
            ExitCode::SUCCESS // This is expected behavior
        }
        Err(e) => {
            eprintln!("Error: {}", e);
            ExitCode::from(1)
        }
    }
}
