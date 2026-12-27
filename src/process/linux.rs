//! Linux-specific memory reader using process_vm_readv

use crate::error::{Result, TracemoonError};
use crate::process::reader::{map_read_error, ProcessMemoryReader};
use read_process_memory::{CopyAddress, Pid as RpmPid, ProcessHandle};
use remoteprocess::Pid;

/// Linux memory reader using read-process-memory crate
pub struct LinuxMemoryReader {
    handle: ProcessHandle,
}

impl LinuxMemoryReader {
    /// Create a new Linux memory reader for the given process
    pub fn new(pid: Pid) -> Result<Self> {
        let handle: ProcessHandle = (pid as RpmPid).try_into().map_err(|e: std::io::Error| {
            let err_str = e.to_string();
            if err_str.contains("Permission denied") || err_str.contains("EPERM") {
                TracemoonError::PermissionDenied { pid }
            } else if err_str.contains("No such process") || err_str.contains("ESRCH") {
                TracemoonError::ProcessNotFound { pid }
            } else {
                TracemoonError::Other(format!("Failed to attach to process {}: {}", pid, e))
            }
        })?;

        Ok(Self { handle })
    }
}

impl ProcessMemoryReader for LinuxMemoryReader {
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
    fn cross_page_short_read_is_an_error() {
        let reader = LinuxMemoryReader::new(std::process::id() as Pid).unwrap();
        use std::os::fd::AsRawFd;
        // Keep the second page mapped beyond EOF. Another test thread cannot
        // reuse the address, and the /proc fallback cannot read it either.
        let file = tempfile::tempfile().unwrap();
        unsafe {
            let page = libc::sysconf(libc::_SC_PAGESIZE) as usize;
            file.set_len(page as u64).unwrap();
            let base = libc::mmap(
                std::ptr::null_mut(),
                2 * page,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                file.as_raw_fd(),
                0,
            );
            assert_ne!(base, libc::MAP_FAILED);
            let end = base as usize + page;
            let short = reader.read_memory(end - 4, 8);
            let full = reader.read_memory(end - 8, 8);
            assert_eq!(libc::munmap(base, 2 * page), 0);
            assert!(full.is_ok());
            assert!(short.is_err());
        }
    }

    #[test]
    fn test_self_read() {
        // Test reading from our own process
        let pid = std::process::id() as Pid;

        // This may fail without elevated permissions
        match LinuxMemoryReader::new(pid) {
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
                        println!("Read failed (expected without ptrace permissions): {}", e);
                    }
                }
            }
            Err(e) => {
                println!(
                    "Could not create reader (expected without permissions): {}",
                    e
                );
            }
        }
    }
}
