//! macOS-specific memory reader using Mach VM APIs

use super::native_stack::macos::TaskPort;
use crate::error::{Result, TracemoonError};
use crate::process::reader::{map_read_error, ProcessMemoryReader};
use read_process_memory::{CopyAddress, ProcessHandle};
use remoteprocess::Pid;

/// macOS memory reader using read-process-memory crate
pub struct MacOSMemoryReader {
    handle: ProcessHandle,
    _port: TaskPort,
}

impl MacOSMemoryReader {
    /// Create a new macOS memory reader for the given process
    ///
    /// Note: This requires elevated privileges (sudo) on macOS due to
    /// task_for_pid restrictions.
    pub fn new(pid: Pid) -> Result<Self> {
        // task_for_pid returns a Mach status, not errno. Keep the send
        // right alive for exactly this reader's lifetime (also in MCP).
        let port = TaskPort::acquire(pid).ok_or_else(|| {
            if super::process_exists(pid) {
                TracemoonError::PermissionDenied { pid }
            } else {
                TracemoonError::ProcessNotFound { pid }
            }
        })?;
        let handle = ProcessHandle::try_from(port.0)?;
        Ok(Self {
            handle,
            _port: port,
        })
    }
}

impl ProcessMemoryReader for MacOSMemoryReader {
    fn read_memory(&self, addr: usize, len: usize) -> Result<Vec<u8>> {
        let mut buffer = vec![0u8; len];

        self.handle
            .copy_address(addr, &mut buffer)
            .map_err(|e| map_read_error(addr, e))?;

        Ok(buffer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_self_read() {
        // Test reading from our own process
        let pid = std::process::id() as Pid;

        // This typically requires sudo on macOS
        match MacOSMemoryReader::new(pid) {
            Ok(reader) => {
                // Try to read a known value
                let value: u64 = 0xDEADBEEF;
                let addr = &value as *const u64 as usize;

                match reader.read_memory(addr, 8) {
                    Ok(bytes) => {
                        let read_value = u64::from_ne_bytes(bytes[..8].try_into().unwrap());
                        assert_eq!(read_value, value);
                    }
                    Err(e) => {
                        println!("Read failed (expected without sudo): {}", e);
                    }
                }
            }
            Err(e) => {
                println!("Could not create reader (expected without sudo): {}", e);
            }
        }
    }
}
