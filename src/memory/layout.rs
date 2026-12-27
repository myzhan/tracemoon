//! 64-bit Lua heap ABIs checked against stock and skynet headers in tests/c.
//! Shared offsets are constants. Fields whose representation changes are
//! decoded here so live and core readers cannot select different rules.
use crate::error::{Result, TracemoonError};
use crate::lua::LuaVersion;
use crate::process::{read_struct, ProcessMemoryReader};

pub fn at(base: usize, offset: usize) -> usize {
    base.saturating_add(offset)
}

/// Lua 5.5.1 changed LUAI_MAXALIGN. On both supported Linux ABIs
/// long double aligns user values to 16 bytes, regardless of the reader host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeapVersion {
    V54,
    V55,
    V550,
    V551,
}

impl HeapVersion {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "5.4" => Some(Self::V54),
            "5.5" => Some(Self::V55),
            "5.5.0" => Some(Self::V550),
            "5.5.1" => Some(Self::V551),
            _ => None,
        }
    }

    fn merge(a: Self, b: Self) -> Result<Self> {
        match (a, b) {
            (Self::V55, Self::V550 | Self::V551) => Ok(b),
            (Self::V550 | Self::V551, Self::V55) => Ok(a),
            _ if a == b => Ok(a),
            _ => Err(TracemoonError::Config(
                "Found conflicting Lua versions for heap analysis".into(),
            )),
        }
    }

    pub fn scan(found: &mut Option<Self>, bytes: &[u8]) -> Result<()> {
        for (i, marker) in bytes.windows(7).enumerate() {
            let v = match marker {
                b"Lua 5.4" => Self::V54,
                b"Lua 5.5" => match bytes.get(i + 7..i + 9) {
                    Some(b".0") if !bytes.get(i + 9).is_some_and(u8::is_ascii_digit) => Self::V550,
                    Some(b".1") if !bytes.get(i + 9).is_some_and(u8::is_ascii_digit) => Self::V551,
                    Some([b'.', d]) if d.is_ascii_digit() => {
                        return Err(TracemoonError::Config(
                            "Unsupported Lua 5.5 patch release".into(),
                        ))
                    }
                    _ => Self::V55,
                },
                _ => continue,
            };
            *found = Some(if let Some(old) = *found {
                Self::merge(old, v)?
            } else {
                v
            });
        }
        Ok(())
    }
}

pub const GLOBAL: usize = 24;
pub const REGISTRY: usize = 64;
pub const LISTS: [(usize, &str); 4] = [
    (112, "allgc"),
    (128, "finobj"),
    (176, "tobefnz"),
    (184, "fixedgc"),
];
pub const MAIN_THREAD: usize = 264;
pub const MEMERR: usize = 272;
pub const TABLE_FLAGS: usize = 10;
pub const TABLE_LOG_NODES: usize = 11;
pub const TABLE_LIMIT: usize = 12;
pub const TABLE_ARRAY: usize = 16;
pub const TABLE_NODE: usize = 24;
pub const TABLE_LASTFREE: usize = 32;
pub const NODE_SIZE: usize = 24;
pub const NODE_KEY_TAG: usize = 9;
pub const NODE_KEY_VALUE: usize = 16;

pub const STRING_SHORT_LENGTH: usize = 11;
pub const CLOSURE_COUNT: usize = 10;
pub const CLOSURE_PROTO: usize = 24;
pub const CLOSURE_VALUES: usize = 32;
pub const UPVALUE_POINTER: usize = 16;
pub const UPVALUE_NEXT: usize = 24;
pub const USER_COUNT: usize = 10;
pub const USER_LENGTH: usize = 16;
pub const USER_META: usize = 24;
pub const THREAD_TOP: usize = 16;
pub const THREAD_STACK_END: usize = 40;
pub const THREAD_STACK: usize = 48;
pub const THREAD_OPEN_UPVALUE: usize = 56;
pub const THREAD_NCI: usize = 12;

pub const PROTO_SIZE: u64 = 128;
pub const PROTO_ARRAYS: [(usize, usize, usize, &str); 7] = [
    (20, 56, 16, "constant"),
    (24, 64, 4, "code"),
    (32, 72, 8, "proto"),
    (16, 80, 16, "upvalue-name"),
    (28, 88, 1, "lineinfo"),
    (40, 96, 8, "abslineinfo"),
    (36, 104, 16, "local-name"),
];
pub const PROTO_SOURCE: usize = 112;
pub const PROTO_LINE: usize = 44;
pub const PROTO_UPVALUES: usize = 80;
pub const PROTO_UPVALUE_COUNT: usize = 16;

#[derive(Clone, Copy)]
pub struct HeapLayout {
    pub version: LuaVersion,
    pub abi: &'static str,
    pub gc_state: usize,
    pub memerr: usize,
    pub tm_names: usize,
    pub metatables: usize,
    pub thread_size: u64,
    string_data: usize,
    pub user_values: Option<usize>,
    pub shared_age: Option<u8>,
}

pub struct StringInfo {
    pub external: bool,
    pub data: usize,
    pub length: usize,
    pub allocated: u64,
}

pub struct TableInfo {
    pub array_count: usize,
    pub nodes: usize,
    pub allocated: u64,
    pub meta: usize,
    pub split_array: bool,
}

fn invalid(message: &str) -> TracemoonError {
    TracemoonError::Other(message.into())
}

impl HeapLayout {
    pub fn resolve(
        explicit: Option<HeapVersion>,
        detected: Option<HeapVersion>,
        skynet: bool,
    ) -> Result<Self> {
        use HeapVersion::*;
        let version =
            match (explicit, detected) {
                (Some(a), Some(b)) => HeapVersion::merge(a, b)?,
                (Some(v), None) | (None, Some(v)) => v,
                (None, None) => return Err(TracemoonError::Config(
                    "Cannot detect Lua heap version. Supply --lua-version for a verified target"
                        .into(),
                )),
            };
        if version == V54 {
            return Ok(if skynet {
                Self::skynet54()
            } else {
                Self::lua54()
            });
        }
        let mut abi = if skynet {
            Self::skynet55()
        } else {
            Self::lua55()
        };
        match version {
            V551 => {
                abi.user_values = Some(48);
                abi.abi = if skynet {
                    "skynet-lua55-uv48"
                } else {
                    "lua55-uv48"
                };
            }
            V55 => abi.user_values = None,
            _ => {}
        }
        Ok(abi)
    }
    pub fn lua54() -> Self {
        Self {
            version: LuaVersion::Lua54,
            abi: "lua54",
            gc_state: 101,
            memerr: MEMERR,
            tm_names: 280,
            metatables: 480,
            thread_size: 208,
            string_data: 24,
            user_values: Some(40),
            shared_age: None,
        }
    }
    pub fn skynet54() -> Self {
        // This fork removes global_State.seed and adds TString.id.
        Self {
            abi: "skynet-lua54",
            gc_state: 97,
            string_data: 32,
            shared_age: Some(7),
            ..Self::lua54()
        }
    }
    pub fn lua55() -> Self {
        Self {
            version: LuaVersion::Lua55,
            abi: "lua55",
            gc_state: 107,
            memerr: 264,
            tm_names: 272,
            metatables: 472,
            thread_size: 216,
            string_data: 24,
            user_values: Some(40),
            shared_age: None,
        }
    }
    pub fn skynet55() -> Self {
        // The 5.5 fork keeps the stock global_State, but still has TString.id.
        Self {
            abi: "skynet-lua55",
            string_data: 32,
            shared_age: Some(7),
            ..Self::lua55()
        }
    }

    pub fn main_thread(self, r: &dyn ProcessMemoryReader, g: usize) -> Result<usize> {
        match self.version {
            LuaVersion::Lua54 => Ok(read_struct::<u64>(r, at(g, MAIN_THREAD))? as usize),
            LuaVersion::Lua55 => Ok(at(g, 1416)), // embedded global_State.mainth.l
        }
    }

    pub fn call_infos(self, r: &dyn ProcessMemoryReader, addr: usize) -> Result<u64> {
        match self.version {
            LuaVersion::Lua54 => Ok(read_struct::<u16>(r, at(addr, THREAD_NCI))? as u64),
            LuaVersion::Lua55 => {
                let n = read_struct::<i32>(r, at(addr, 184))?;
                if !(0..=1_000_000).contains(&n) {
                    return Err(invalid("Invalid CallInfo count"));
                }
                Ok(n as u64)
            }
        }
    }

    pub fn fixed_proto(self, r: &dyn ProcessMemoryReader, addr: usize) -> Result<bool> {
        Ok(self.version == LuaVersion::Lua55 && read_struct::<u8>(r, at(addr, 11))? & 4 != 0)
    }

    pub fn string(self, r: &dyn ProcessMemoryReader, addr: usize, tag: u8) -> Result<StringInfo> {
        let slot = at(addr, self.string_data);
        let length = match tag {
            4 => read_struct::<u8>(r, at(addr, STRING_SHORT_LENGTH))? as usize,
            20 => read_struct::<u64>(r, at(addr, self.string_data - 8))? as usize,
            _ => return Err(invalid("Invalid string tag")),
        };
        let size = |header: usize| {
            (header as u64)
                .checked_add(length as u64)
                .and_then(|n| n.checked_add(1))
                .ok_or_else(|| invalid("String size overflow"))
        };
        if tag == 4 || self.version == LuaVersion::Lua54 {
            return Ok(StringInfo {
                external: false,
                data: slot,
                length,
                allocated: size(self.string_data)?,
            });
        }
        // 5.5 stores the long-string kind in signed shrlen. External
        // storage belongs to the caller even when it provides a deallocator.
        let header = self.string_data + 8;
        let data = read_struct::<u64>(r, slot)? as usize;
        let kind = read_struct::<i8>(r, at(addr, STRING_SHORT_LENGTH))?;
        let allocated = match kind {
            -1 => size(header)?,
            -2 => header as u64,
            -3 => (header + 16) as u64,
            _ => return Err(invalid("Invalid Lua 5.5 long-string kind")),
        };
        Ok(StringInfo {
            // Lua's loadlib also uses a const literal with a cleanup
            // callback. LSTRMEM describes ownership, not mutability.
            external: matches!(kind, -2 | -3),
            data,
            length,
            allocated,
        })
    }

    pub fn table(self, r: &dyn ProcessMemoryReader, addr: usize, max: usize) -> Result<TableInfo> {
        let flags = read_struct::<u8>(r, at(addr, TABLE_FLAGS))?;
        let limit = read_struct::<u32>(r, at(addr, TABLE_LIMIT))? as usize;
        let log = read_struct::<u8>(r, at(addr, TABLE_LOG_NODES))?;
        let capacity = 1usize
            .checked_shl(log.into())
            .ok_or_else(|| invalid("Invalid table hash capacity"))?;
        if capacity > max || limit > max {
            return Err(invalid("Table capacity exceeds slot limit"));
        }
        match self.version {
            LuaVersion::Lua54 => {
                let array_count = if flags & 128 == 0 {
                    limit
                } else {
                    limit
                        .checked_next_power_of_two()
                        .ok_or_else(|| invalid("Table array overflow"))?
                };
                if array_count > max {
                    return Err(invalid("Table capacity exceeds slot limit"));
                }
                let nodes = if read_struct::<u64>(r, at(addr, TABLE_LASTFREE))? == 0 {
                    0
                } else {
                    capacity
                };
                Ok(TableInfo {
                    array_count,
                    nodes,
                    allocated: 56 + (array_count * 16 + nodes * NODE_SIZE) as u64,
                    meta: 40,
                    split_array: false,
                })
            }
            LuaVersion::Lua55 => {
                let nodes = if flags & 64 != 0 { 0 } else { capacity };
                // ltable.c allocates the unsigned hint only for nonempty
                // arrays and a preceding Limbox only for >=8 hash slots.
                let array_bytes = if limit == 0 { 0 } else { limit * 9 + 4 };
                let hash_bytes = nodes * NODE_SIZE + if nodes >= 8 { 8 } else { 0 };
                Ok(TableInfo {
                    array_count: limit,
                    nodes,
                    allocated: 48 + (array_bytes + hash_bytes) as u64,
                    meta: 32,
                    split_array: true,
                })
            }
        }
    }
}
