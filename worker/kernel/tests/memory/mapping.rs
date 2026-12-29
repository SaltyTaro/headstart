use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::fd::AsRawFd;

use virtax_host_module::{Memory, PAGE};

pub(crate) struct Mapping {
    address: *mut u8,
    pub(crate) size: usize,
    pub(crate) memory: Memory,
}

impl Mapping {
    pub(crate) fn of(memory: Memory) -> Self {
        let size = usize::try_from(memory.size().0).expect("the test machine can do this");
        // SAFETY: a shared mapping of the memory's descriptor, which the mapping keeps open.
        let address = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                memory.file().as_raw_fd(),
                0,
            )
        };
        assert_ne!(
            address,
            libc::MAP_FAILED,
            "{}",
            std::io::Error::last_os_error()
        );
        Self {
            address: address.cast(),
            size,
            memory,
        }
    }

    pub(crate) fn page(&self, index: u64) -> &[u8] {
        let offset = usize::try_from(index * PAGE).expect("the test machine can do this");
        assert!(offset < self.size);
        // SAFETY: the page lies inside the live mapping.
        unsafe { std::slice::from_raw_parts(self.address.add(offset), PAGE as usize) }
    }

    /// Changes the protection of the whole mapping, as a vmm's mprotect does.
    pub(crate) fn protect(&self, protection: libc::c_int) {
        // SAFETY: the whole live mapping, made by mmap with this address and size.
        let answer = unsafe { libc::mprotect(self.address.cast(), self.size, protection) };
        assert_eq!(answer, 0, "{}", std::io::Error::last_os_error());
    }

    pub(crate) fn address(&self) -> Address {
        Address(self.address)
    }

    /// The same memory mapped once more, as another process has it.
    pub(crate) fn beside(&self) -> Beside {
        // SAFETY: a shared mapping of the memory's descriptor, which `self` keeps open; the mapping itself stays without it.
        let address = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                self.size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                self.memory.file().as_raw_fd(),
                0,
            )
        };
        assert_ne!(
            address,
            libc::MAP_FAILED,
            "{}",
            std::io::Error::last_os_error()
        );
        Beside {
            address: address.cast(),
            size: self.size,
        }
    }

    /// Puts memory of the process's own in the mapping's place, at the same
    /// address, and lets go of the region's, as the storage server does with
    /// a machine's memory once its vmm is gone.
    pub(crate) fn let_go(self) -> Replaced {
        let this = std::mem::ManuallyDrop::new(self);
        // SAFETY: the whole live mapping, which this memory takes the place of.
        let address = unsafe {
            libc::mmap(
                this.address.cast(),
                this.size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        assert_ne!(
            address,
            libc::MAP_FAILED,
            "{}",
            std::io::Error::last_os_error()
        );
        // SAFETY: read once, as `this` is not dropped.
        drop(unsafe { std::ptr::read(&raw const this.memory) });
        Replaced {
            address: this.address,
            size: this.size,
        }
    }

    pub(crate) fn write(&self, index: u64, byte: u8) {
        self.address().write(index, byte);
    }

    pub(crate) fn frame(&self, index: u64) -> u64 {
        let first = self.page(index).as_ptr();
        // SAFETY: the byte lies inside the live mapping; reading it faults the page in.
        let _ = unsafe { first.read_volatile() };
        let mut pagemap = File::open("/proc/self/pagemap").expect("the test machine can do this");
        let virtual_page = (self.address as u64 + index * PAGE) / PAGE;
        pagemap
            .seek(SeekFrom::Start(virtual_page * 8))
            .expect("the test machine can do this");
        let mut entry = [0u8; 8];
        pagemap
            .read_exact(&mut entry)
            .expect("the test machine can do this");
        u64::from_le_bytes(entry) & ((1 << 55) - 1)
    }
}

/// One more mapping of a machine's memory.
pub(crate) struct Beside {
    address: *mut u8,
    size: usize,
}

impl Beside {
    pub(crate) fn address(&self) -> Address {
        Address(self.address)
    }
}

impl Drop for Beside {
    fn drop(&mut self) {
        // SAFETY: the address and size are those mmap returned.
        unsafe { libc::munmap(self.address.cast(), self.size) };
    }
}

/// What was put in a mapping's place.
pub(crate) struct Replaced {
    address: *mut u8,
    size: usize,
}

impl Drop for Replaced {
    fn drop(&mut self) {
        // SAFETY: the address and size are those of the memory put there.
        unsafe { libc::munmap(self.address.cast(), self.size) };
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: the address and size are those mmap returned.
        unsafe { libc::munmap(self.address.cast(), self.size) };
    }
}

pub(crate) struct Address(pub(crate) *mut u8);

// SAFETY: the threads that share the address touch only pages of a live mapping, through volatile reads and writes.
unsafe impl Sync for Address {}

// SAFETY: as for Sync: the address is of a mapping that outlives the threads it is sent to.
unsafe impl Send for Address {}

impl Address {
    pub(crate) fn read(&self, index: u64) -> u8 {
        let offset = usize::try_from(index * PAGE).expect("the test machine can do this");
        // SAFETY: the page lies inside the live mapping.
        unsafe { self.0.add(offset).read_volatile() }
    }

    /// The byte that `write` writes.
    pub(crate) fn written(&self, index: u64) -> u8 {
        let offset = usize::try_from(index * PAGE).expect("the test machine can do this") + 100;
        // SAFETY: the byte lies inside the live mapping.
        unsafe { self.0.add(offset).read_volatile() }
    }

    pub(crate) fn write(&self, index: u64, byte: u8) {
        let offset = usize::try_from(index * PAGE).expect("the test machine can do this") + 100;
        // SAFETY: the byte lies inside the live, writable mapping.
        unsafe { self.0.add(offset).write_volatile(byte) };
    }
}
