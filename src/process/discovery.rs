//! lua_State discovery and Lua version detection in a target process.

use std::collections::HashSet;

use log::debug;
use remoteprocess::Pid;

use crate::error::{Result, TracemoonError};
use crate::lua::{LuaLayout, LuaVersion};
use crate::process::ProcessMemoryReader;

/// Discovers lua_State address(es) in a target process by memory scanning.
pub struct LuaStateDiscovery<'a> {
    reader: &'a dyn ProcessMemoryReader,
    layout: &'a LuaLayout,
    pid: Pid,
}

impl<'a> LuaStateDiscovery<'a> {
    /// Create a new discovery instance for a given layout.
    pub fn new(reader: &'a dyn ProcessMemoryReader, layout: &'a LuaLayout, pid: Pid) -> Self {
        Self {
            reader,
            layout,
            pid,
        }
    }

    /// Only a walkable state is usable. Return its first sample so a short-lived
    /// child doesn't need to survive a second walk after discovery.
    pub fn find_first(&self) -> Result<Option<(usize, Vec<crate::lua::StackFrame>)>> {
        let maps = proc_maps::get_process_maps(self.pid as proc_maps::Pid)
            .map_err(|e| TracemoonError::Other(format!("Failed to get memory maps: {e}")))?;
        let walker = crate::lua::StackWalker::new(self.reader, self.layout);
        for map in maps {
            if !map.is_read() || !map.is_write() || map.size() > 512 * 1024 * 1024 {
                continue;
            }
            if let Some(path) = map.filename() {
                let name = path.to_string_lossy();
                if !name.contains("heap") && !name.is_empty() && !name.contains("lua") {
                    continue;
                }
            }
            let found = scan_range(
                self.reader,
                self.layout,
                map.start(),
                map.size(),
                |addr| match walker.walk(addr) {
                    Ok(frames) if !frames.is_empty() => Ok(Some((addr, frames))),
                    Err(TracemoonError::ProcessExited) => Err(TracemoonError::ProcessExited),
                    _ => Ok(None),
                },
                |_, e| match e {
                    TracemoonError::ProcessExited => Err(e),
                    _ => Ok(()),
                },
            )?;
            if found.is_some() {
                return Ok(found);
            }
        }
        Ok(None)
    }
}

const CHUNK: usize = 64 * 1024;

/// Both fields live in the same aligned word. Scan the word containing the
/// tag, so a state starting eight bytes before a chunk boundary is seen once.
/// CPU callers can stop early, heap callers validate every candidate instead.
pub(crate) fn scan_range<T>(
    reader: &dyn ProcessMemoryReader,
    layout: &LuaLayout,
    base: usize,
    size: usize,
    mut visit: impl FnMut(usize) -> Result<Option<T>>,
    mut on_error: impl FnMut(usize, TracemoonError) -> Result<()>,
) -> Result<Option<T>> {
    let status = layout.ls_status - layout.ls_tt;
    for offset in (0..size).step_by(CHUNK) {
        let start = base.saturating_add(offset);
        let len = CHUNK.min(size - offset);
        let read = crate::process::reader::validate_addr(start, len)
            .and_then(|_| reader.read_memory(start, len));
        let bytes = match read {
            Ok(bytes) if bytes.len() == len => bytes,
            Ok(_) => {
                on_error(
                    start,
                    TracemoonError::Other("Short VM discovery read".into()),
                )?;
                continue;
            }
            Err(e) => {
                on_error(start, e)?;
                continue;
            }
        };
        for i in (0..len.saturating_sub(status)).step_by(8) {
            if bytes[i] == crate::lua::types::LUA_TTHREAD && bytes[i + status] <= 6 {
                if let Some(relative) = (offset + i).checked_sub(layout.ls_tt) {
                    if let Some(found) = visit(base.saturating_add(relative))? {
                        return Ok(Some(found));
                    }
                }
            }
        }
    }
    Ok(None)
}

/// Visit each mapped executable or library once, before any live heap capture freezes the target.
pub fn mapped_files(pid: Pid) -> impl Iterator<Item = (std::path::PathBuf, Vec<u8>)> {
    let mut seen = HashSet::new();
    proc_maps::get_process_maps(pid as proc_maps::Pid)
        .unwrap_or_default()
        .into_iter()
        .filter(|map| map.is_exec())
        .filter_map(move |map| {
            let path = map.filename()?.to_path_buf();
            if !seen.insert(path.clone()) {
                return None;
            }
            let data = std::fs::read(&path).ok()?;
            Some((path, data))
        })
}

/// Detect the target's Lua version by scanning its mapped executable files on
/// disk for the `Lua 5.N` release string embedded in rodata.
pub fn detect_lua_version(pid: Pid) -> Option<LuaVersion> {
    for (path, data) in mapped_files(pid) {
        // Later versions are more specific; check 5.5 before 5.4.
        if find_bytes(&data, b"Lua 5.5").is_some() {
            debug!("Detected Lua 5.5 from {}", path.display());
            return Some(LuaVersion::Lua55);
        }
        if find_bytes(&data, b"Lua 5.4").is_some() {
            debug!("Detected Lua 5.4 from {}", path.display());
            return Some(LuaVersion::Lua54);
        }
    }

    None
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_batches_reads_and_stops_at_a_valid_boundary_candidate() {
        use crate::process::reader::testing::WindowReader;
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Counted(WindowReader, AtomicUsize);
        impl ProcessMemoryReader for Counted {
            fn read_memory(&self, addr: usize, len: usize) -> Result<Vec<u8>> {
                self.1.fetch_add(1, Ordering::Relaxed);
                self.0.read_memory(addr, len)
            }
        }
        let base = 0x1000;
        let mut r = WindowReader::new(base, CHUNK * 3);
        let layout = LuaLayout::for_version(LuaVersion::Lua55);
        r.write_u8(base + 8, 8);
        r.write_u8(base + 16, 8);
        r.write_u8(base + 19, 7); // rejected locally by the 5.5 status offset
        r.write_u8(base + CHUNK, 8);
        let r = Counted(r, AtomicUsize::new(0));
        let mut seen = Vec::new();
        let found = scan_range(
            &r,
            &layout,
            base,
            CHUNK * 3,
            |addr| {
                seen.push(addr);
                Ok((addr != base).then_some(addr))
            },
            |_, e| Err(e),
        )
        .unwrap();
        assert_eq!(found, Some(base + CHUNK - 8));
        assert_eq!(seen, [base, base + CHUNK - 8]);
        assert_eq!(r.1.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn test_find_bytes() {
        assert_eq!(find_bytes(b"hello Lua 5.4 world", b"Lua 5.4"), Some(6));
        assert_eq!(find_bytes(b"nothing here", b"Lua 5.5"), None);
    }
}
