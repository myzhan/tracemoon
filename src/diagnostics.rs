//! Best-effort discovery. A readable page does not prove ptrace/freeze permission.
use crate::agent::Options;
use crate::error::{Result, TracemoonError as Error};
use crate::lua::LuaLayout;
use crate::process::{create_reader, detect_lua_version, process_exists, SkynetDiscovery};
use serde_json::{json, Value};

fn candidates(q: &Options) -> Result<Value> {
    let output = std::process::Command::new("/bin/ps")
        .args(["-A", "-o", "pid=,comm="])
        .output()?;
    if !output.status.success() {
        return Err(Error::Other("Cannot list processes".into()));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut rows: Vec<_> = text
        .lines()
        .filter_map(|s| {
            let (pid, path) = s.trim().split_once(char::is_whitespace)?;
            let name = path.trim().rsplit('/').next()?;
            let lower = name.to_ascii_lowercase();
            (lower.starts_with("lua") || lower.contains("skynet"))
                .then_some((pid.parse::<i32>().ok()?, name))
        })
        .collect();
    rows.sort();
    Ok(q.page(
        json!({"basis":"executable_name"}),
        rows.len(),
        rows.into_iter()
            .map(|(pid, name)| json!({"pid":pid,"name":name})),
    ))
}

/// Do not mistake a denied read for an idle VM. An inaccessible page
/// by itself is inconclusive, so only propagate explicit permission errors.
#[cfg(target_os = "linux")]
pub(crate) fn check_access(pid: i32) -> Result<()> {
    let denied = Error::PermissionDenied { pid };
    let maps = match proc_maps::get_process_maps(pid) {
        Ok(maps) => maps,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return Err(denied),
        Err(_) => return Ok(()),
    };
    if let Some(map) = maps
        .iter()
        .find(|m| m.is_read() && m.start() >= 4096 && m.size() > 0)
    {
        if let Err(Error::MemoryRead { source, .. }) =
            create_reader(pid)?.read_memory(map.start(), 1)
        {
            if source.kind() == std::io::ErrorKind::PermissionDenied {
                return Err(denied);
            }
        }
    }
    Ok(())
}

pub fn run(q: &Options) -> Result<Value> {
    if q.command == "ps" {
        return candidates(q);
    }
    let mut data = json!({"os":std::env::consts::OS,"arch":std::env::consts::ARCH,
        "live_heap_supported":cfg!(all(target_os="linux",target_pointer_width="64")),
        "native_stack_supported":cfg!(any(target_os="macos",all(target_os="linux",target_arch="x86_64"))),
        "offline_heap_supported":true,"heap_lua_versions":["5.4","5.5"],"cpu_lua_versions":["5.4","5.5"],
        "freeze_permission":null});
    #[cfg(target_os = "linux")]
    {
        data["ptrace_scope"] = json!(
            std::fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope")
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok())
        );
    }
    let Some(pid) = q.value("pid").and_then(|s| s.parse::<i32>().ok()) else {
        return Ok(data);
    };
    if !process_exists(pid) {
        return Err(Error::ProcessNotFound { pid });
    }
    #[cfg(target_os = "linux")]
    if q.command == "services" {
        check_access(pid)?;
    }
    let h = SkynetDiscovery::resolve_h(pid);
    data["pid"] = json!(pid);
    data["skynet_symbol_found"] = json!(h.is_some());
    let reader = create_reader(pid);
    if q.command == "doctor" {
        let readable = match reader {
            Ok(r) => proc_maps::get_process_maps(pid as proc_maps::Pid)
                .ok()
                .and_then(|maps| {
                    maps.into_iter()
                        .find(|m| m.is_read() && m.size() > 0 && m.start() >= 4096)
                })
                .map(|m| r.read_memory(m.start(), 1).is_ok()),
            Err(_) => Some(false),
        };
        data["memory_read_probe"] = json!(readable);
        match crate::memory::live_layout(pid, None, h.is_some()) {
            Ok(layout) => {
                data["lua_version"] = json!(layout.version.as_str());
                data["heap_version_supported"] = json!(layout.user_values.map(|_| true));
                data["heap_abi"] = json!(layout.user_values.map(|_| layout.abi));
                if layout.user_values.is_none() {
                    data["heap_version_note"] =
                        json!("Verify userdata alignment with --lua-version 5.5.0 or 5.5.1");
                }
            }
            Err(error) => {
                let detected = detect_lua_version(pid);
                data["lua_version"] = json!(detected.map(|v| v.as_str()));
                data["heap_version_supported"] = json!(detected.map(|_| false));
                data["heap_version_note"] = json!(error.to_string());
            }
        }
        return Ok(data);
    }
    let reader = reader?;
    let h = h.ok_or_else(|| Error::Config("No resolvable skynet H symbol".into()))?;
    let version = q
        .value("lua-version")
        .map(str::parse)
        .transpose()?
        .or_else(|| detect_lua_version(pid))
        .ok_or_else(|| Error::Config("Verify Lua ABI and supply --lua-version".into()))?;
    data["lua_version"] = json!(version.as_str());
    let layout = LuaLayout::for_skynet(version);
    let mut issues = Vec::new();
    let mut vms = SkynetDiscovery::new(reader.as_ref(), &layout, h).enumerate(|msg| {
        if issues.len() < 16 {
            issues.push(msg);
        }
        Ok(())
    })?;
    vms.sort_by_key(|vm| vm.handle);
    data["incomplete"] = json!(!issues.is_empty());
    data["diagnostics"] = json!(issues);
    Ok(q.page(data,vms.len(),vms.iter().map(|vm|json!({"handle":format!(":{:08x}",vm.handle),"label":vm.label,"lua_state":format!("0x{:x}",vm.lua_state_addr)}))))
}
