//! Skynet-aware multi-VM discovery.
//!
//! A skynet process hosts many Lua VMs — one running coroutine (`snlua.activeL`)
//! per service. This walks the exported `H` (`struct handle_storage *`) global to
//! enumerate every service slot, and for each `snlua` service resolves its live
//! `activeL` and registered service name.
//!
//! Offsets verified against skynet's `skynet-src/skynet_handle.c`,
//! `skynet_server.c` and the `snlua` service on x86_64:
//! - `handle_storage`: `slot_size`(int)@16, `slot`(skynet_context**)@24,
//!   `name_count`(int)@36, `name`(handle_name*)@40.
//! - `handle_name`: `char* name`@0, `uint32_t handle`@8 (16-byte stride).
//! - `skynet_context`: `instance`@0, `mod`@8 (module name pointer @0), `handle`@96.
//! - `snlua`: `activeL`@40.

use std::collections::HashMap;

use log::{debug, info};
use remoteprocess::Pid;

use crate::error::{Result, TracemoonError};
use crate::lua::LuaLayout;
use crate::process::reader::validate_addr;
use crate::process::{read_string, read_struct, ProcessMemoryReader};
use crate::symbols::resolve_symbol_address;

// --- handle_storage offsets ---
const HS_SLOT_SIZE: usize = 16;
const HS_SLOT: usize = 24;
const HS_NAME_COUNT: usize = 36;
const HS_NAME: usize = 40;
// --- handle_name ---
const HN_STRIDE: usize = 16;
const HN_NAME: usize = 0;
const HN_HANDLE: usize = 8;
// --- skynet_context ---
const CTX_INSTANCE: usize = 0;
const CTX_MODULE: usize = 8;
const CTX_HANDLE: usize = 96;
// --- snlua ---
const SNLUA_ACTIVEL: usize = 40;

fn at(base: usize, offset: usize) -> usize {
    base.saturating_add(offset)
}

/// Read fixed-stride arrays in bounded batches. A missing page in a core
/// should only cost us the affected entries, so retry a failed batch by item.
fn entries<const N: usize>(
    reader: &dyn ProcessMemoryReader,
    base: usize,
    count: usize,
    mut visit: impl FnMut(usize, Result<&[u8]>) -> Result<()>,
) -> Result<()> {
    let batch = 64 * 1024 / N;
    let read = |first: usize, n: usize| {
        let addr = at(base, first.saturating_mul(N));
        let len = n * N;
        validate_addr(addr, len)?;
        let bytes = reader.read_memory(addr, len)?;
        if bytes.len() != len {
            return Err(TracemoonError::Other("Short skynet array read".into()));
        }
        Ok(bytes)
    };
    for first in (0..count).step_by(batch) {
        let n = batch.min(count - first);
        match read(first, n) {
            Ok(bytes) => {
                for (i, entry) in bytes.as_chunks::<N>().0.iter().enumerate() {
                    visit(first + i, Ok(entry))?;
                }
            }
            Err(TracemoonError::ProcessExited) => return Err(TracemoonError::ProcessExited),
            Err(e) if n == 1 => visit(first, Err(e))?,
            Err(_) => {
                for i in first..first + n {
                    match read(i, 1) {
                        Ok(bytes) => visit(i, Ok(&bytes))?,
                        Err(e) => visit(i, Err(e))?,
                    }
                }
            }
        }
    }
    Ok(())
}

fn pointer(bytes: &[u8], offset: usize) -> usize {
    u64::from_ne_bytes(
        bytes[offset..offset + 8]
            .try_into()
            .expect("fixed array stride"),
    ) as usize
}

/// One discovered Lua VM (a skynet service's running coroutine).
#[derive(Debug, Clone)]
pub struct LuaVm {
    pub handle: u32,
    pub lua_state_addr: usize,
    pub label: String,
}

/// Skynet-aware discovery, keyed off the runtime address of the `H` global.
pub struct SkynetDiscovery<'a> {
    reader: &'a dyn ProcessMemoryReader,
    layout: &'a LuaLayout,
    h_addr: usize,
}

impl<'a> SkynetDiscovery<'a> {
    /// Try to detect a skynet process by resolving the `H` symbol, returning
    /// its runtime address. Returns `None` for non-skynet targets.
    pub fn resolve_h(pid: Pid) -> Option<usize> {
        let h_addr = resolve_symbol_address(pid, "H")?;
        info!("Detected skynet process (H @ 0x{:x})", h_addr);
        Some(h_addr)
    }

    /// Build a discovery bound to an already-resolved `H` runtime address.
    pub fn new(reader: &'a dyn ProcessMemoryReader, layout: &'a LuaLayout, h_addr: usize) -> Self {
        Self {
            reader,
            layout,
            h_addr,
        }
    }

    /// Live sampling can skip torn slots. Heap callers record the same failures
    /// as incomplete coverage and can stop retries when their budget expires.
    pub fn enumerate(&self, mut issue: impl FnMut(String) -> Result<()>) -> Result<Vec<LuaVm>> {
        let r = self.reader;
        let hs = read_struct::<u64>(r, self.h_addr)? as usize;
        if hs < 0x1000 {
            return Ok(Vec::new());
        }
        let slot_size = read_struct::<i32>(r, at(hs, HS_SLOT_SIZE))? as usize;
        let slot = read_struct::<u64>(r, at(hs, HS_SLOT))? as usize;
        if slot < 0x1000 || slot_size == 0 || slot_size > 1_000_000 {
            return Err(TracemoonError::Other(
                "Implausible skynet slot table".into(),
            ));
        }

        let mut names = HashMap::new();
        let name_table = read_struct::<i32>(r, at(hs, HS_NAME_COUNT)).and_then(|n| match n {
            0 => Ok((0, 0)),
            1..=1_000_000 => {
                let array = read_struct::<u64>(r, at(hs, HS_NAME))? as usize;
                validate_addr(array, n as usize * HN_STRIDE)?;
                Ok((array, n as usize))
            }
            _ => Err(TracemoonError::Other(format!(
                "Invalid skynet name count {n}"
            ))),
        });
        // A failed name table still allows lookup by numeric handle.
        match name_table {
            Err(TracemoonError::ProcessExited) => return Err(TracemoonError::ProcessExited),
            Err(e) => issue(format!("skynet name table: {e}"))?,
            Ok((array, count)) => entries::<HN_STRIDE>(r, array, count, |i, entry| {
                let bytes = match entry {
                    Ok(bytes) => bytes,
                    Err(e) => return issue(format!("skynet name entry {i}: {e}")),
                };
                let handle = u32::from_ne_bytes(
                    bytes[HN_HANDLE..HN_HANDLE + 4]
                        .try_into()
                        .expect("handle stride"),
                );
                // Preserve the first registered label when a handle has aliases.
                names
                    .entry(handle)
                    .or_insert_with(|| pointer(bytes, HN_NAME));
                Ok(())
            })?,
        }

        let mut vms = Vec::new();
        entries::<8>(r, slot, slot_size, |i, entry| {
            let ctx = match entry {
                Ok(bytes) => pointer(bytes, 0),
                Err(e) => return issue(format!("skynet slot {i}: {e}")),
            };
            if ctx == 0 {
                return Ok(());
            }
            let active = match self.active_state(ctx) {
                Ok(addr) => addr,
                Err(TracemoonError::ProcessExited) => return Err(TracemoonError::ProcessExited),
                Err(e) => {
                    // Only a known native module justifies skipping an unreadable
                    // instance without a diagnostic. Empty slots were handled above.
                    if self.is_native_service(ctx) {
                        return Ok(());
                    }
                    return issue(format!("skynet slot {i} context 0x{ctx:x}: {e}"));
                }
            };
            let handle = match read_struct::<u32>(r, at(ctx, CTX_HANDLE)) {
                Ok(0) => return issue(format!("skynet slot {i}: missing handle")),
                Ok(handle) => handle,
                Err(e) => return issue(format!("skynet slot {i} handle: {e}")),
            };
            let mut label = format!(":{handle:08x}");
            if let Some(&addr) = names.get(&handle) {
                match read_string(r, addr, 128) {
                    Ok(name) if !name.is_empty() => label = name,
                    Ok(_) => issue(format!("skynet {label}: empty service name"))?,
                    Err(e) => issue(format!("skynet {label} name: {e}"))?,
                }
            }
            debug!("service {label} -> activeL 0x{active:x}");
            vms.push(LuaVm {
                handle,
                lua_state_addr: active,
                label,
            });
            Ok(())
        })?;
        Ok(vms)
    }

    fn active_state(&self, ctx: usize) -> Result<usize> {
        let instance = read_struct::<u64>(self.reader, at(ctx, CTX_INSTANCE))? as usize;
        let active = read_struct::<u64>(self.reader, at(instance, SNLUA_ACTIVEL))? as usize;
        if !self.layout.is_valid_state(self.reader, active) {
            return Err(TracemoonError::InvalidLuaState { addr: active });
        }
        Ok(active)
    }

    fn is_native_service(&self, ctx: usize) -> bool {
        let name = read_struct::<u64>(self.reader, at(ctx, CTX_MODULE))
            .and_then(|module| read_struct::<u64>(self.reader, module as usize))
            .and_then(|addr| read_string(self.reader, addr as usize, 128));
        name.is_ok_and(|name| !name.is_empty() && name.rsplit('.').next() != Some("snlua"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lua::LuaVersion;
    use crate::process::reader::testing::WindowReader;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn names_and_slots_are_batched_and_refreshed_each_tick() {
        struct Counted {
            image: WindowReader,
            array_reads: AtomicUsize,
        }
        impl ProcessMemoryReader for Counted {
            fn read_memory(&self, addr: usize, len: usize) -> Result<Vec<u8>> {
                if (0x2000..0x4000).contains(&addr) {
                    self.array_reads.fetch_add(1, Ordering::Relaxed);
                }
                self.image.read_memory(addr, len)
            }
        }
        let mut image = WindowReader::new(0x1000, 0x20000);
        image.write_u64(0x1000, 0x1100);
        image.write_i32(0x1100 + HS_SLOT_SIZE, 128);
        image.write_u64(0x1100 + HS_SLOT, 0x2000);
        image.write_i32(0x1100 + HS_NAME_COUNT, 129);
        image.write_u64(0x1100 + HS_NAME, 0x3000);
        for i in 0..128 {
            let ctx = 0x4000 + i * 128;
            let handle = i as i32 + 128;
            image.write_u64(0x2000 + i * 8, ctx as u64);
            image.write_u64(ctx, 0x9000);
            image.write_i32(ctx + CTX_HANDLE, handle);
            let name = 0x3000 + i * HN_STRIDE;
            image.write_i32(name + HN_HANDLE, handle);
            image.write_u64(name, (0xa000 + i * 128) as u64);
            image.write(0xa000 + i * 128, format!("worker{i}").as_bytes());
        }
        image.write_i32(0x3800 + HN_HANDLE, 128);
        image.write_u64(0x3800, 0xa080); // alias must not replace the first name
        image.write_u64(0x9000 + SNLUA_ACTIVEL, 0x9100);
        image.write_u8(0x9108, 8);
        image.write_u64(0x9120, 0x9160);
        image.write_u64(0x9130, 0x9200);
        let layout = LuaLayout::for_skynet(LuaVersion::Lua54);
        let mut reader = Counted {
            image,
            array_reads: AtomicUsize::new(0),
        };
        for expected in ["worker0", "updated"] {
            let vms = SkynetDiscovery::new(&reader, &layout, 0x1000)
                .enumerate(|error| panic!("{error}"))
                .unwrap();
            assert_eq!(vms.len(), 128);
            assert_eq!(vms[0].label, expected);
            assert_eq!(vms[127].label, "worker127");
            assert_eq!(reader.array_reads.swap(0, Ordering::Relaxed), 2);
            reader.image.write(0xa000, b"updated");
        }
    }
}
