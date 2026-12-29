use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use virtax_machine::Bytes;

use crate::abi::{self, Plain};
use crate::failures::{NoSuchLayer, NotShared, OutgoingFailure, unknown};
use crate::names::MemoryLayerName;
use crate::pages::{Pages, counted, listed};
use crate::{STORAGE, open_device};

pub struct Storage {
    device: PathBuf,
}

impl Storage {
    pub fn open() -> io::Result<Self> {
        Self::open_at(Path::new(STORAGE))
    }

    pub fn open_at(device: &Path) -> io::Result<Self> {
        open_device(device)?;
        Ok(Self {
            device: device.to_path_buf(),
        })
    }

    fn bind(
        &self,
        layer: &MemoryLayerName,
        partly: bool,
        how: unsafe fn(i32, *mut abi::Open) -> nix::Result<i32>,
    ) -> io::Result<(File, Box<abi::Open>)> {
        let file = open_device(&self.device)?;
        let mut argument = abi::Open::zeroed();
        argument.layer = layer.encode();
        argument.partly = partly.into();
        // SAFETY: how is one of the storage device's open ioctls, which take this struct; it lives through the call.
        unsafe { how(file.as_raw_fd(), &mut *argument) }?;
        Ok((file, argument))
    }

    /// A layer that is whole, to read it; EBUSY says that it is not.
    pub fn outgoing(
        &self,
        layer: &MemoryLayerName,
    ) -> io::Result<Result<Outgoing, OutgoingFailure>> {
        self.read(layer, false)
    }

    /// As [`Self::outgoing`], or a layer told ahead of its pages
    /// ([`Incoming::expect`]) not all of which is here yet: EBUSY then says of
    /// a page read that it is still to come.
    pub fn partly(&self, layer: &MemoryLayerName) -> io::Result<Result<Outgoing, OutgoingFailure>> {
        self.read(layer, true)
    }

    fn read(
        &self,
        layer: &MemoryLayerName,
        partly: bool,
    ) -> io::Result<Result<Outgoing, OutgoingFailure>> {
        let (file, argument) = self.bind(layer, partly, abi::outgoing)?;
        let layer = layer.clone();
        Ok(match argument.failure {
            abi::NONE => Ok(Outgoing { file, layer }),
            abi::NO_SUCH_LAYER => Err(OutgoingFailure::NoSuchLayer(NoSuchLayer { layer })),
            abi::NOT_SHARED => Err(OutgoingFailure::NotShared(NotShared { layer })),
            other => return Err(unknown(other)),
        })
    }

    pub fn incoming(&self, layer: &MemoryLayerName) -> io::Result<Result<Incoming, NoSuchLayer>> {
        let (file, argument) = self.bind(layer, false, abi::incoming)?;
        Ok(match argument.failure {
            abi::NONE => Ok(Incoming {
                file,
                layer: layer.clone(),
                size: Bytes(argument.size),
            }),
            abi::NO_SUCH_LAYER => Err(NoSuchLayer {
                layer: layer.clone(),
            }),
            other => return Err(unknown(other)),
        })
    }
}

/// The pages a layer held through the storage device has now.
fn pages_of(layer: &File) -> io::Result<Vec<Pages>> {
    let Ok(runs) = listed(|runs| {
        let mut argument = abi::Runs {
            runs: runs.as_mut_ptr().addr() as u64,
            capacity: runs.len() as u64,
            count: 0,
        };
        // SAFETY: the argument is the struct this ioctl takes and points at runs, which has room for capacity runs; both live through the call.
        let answer = unsafe { abi::pages(layer.as_raw_fd(), &raw mut argument) };
        counted(answer, argument.count).map(Ok::<u64, std::convert::Infallible>)
    })?;
    Ok(runs)
}

pub struct Outgoing {
    file: File,
    layer: MemoryLayerName,
}

impl Outgoing {
    pub fn layer(&self) -> &MemoryLayerName {
        &self.layer
    }

    pub fn pages(&self) -> io::Result<Vec<Pages>> {
        pages_of(&self.file)
    }

    /// Which of the 64 pages from the `first` on the layer has, a bit for
    /// each, and of which of the others it does not say: those still to come
    /// of a layer opened [`Storage::partly`].
    pub fn has(&self, first: u64) -> io::Result<(u64, u64)> {
        let mut argument = abi::Has {
            first,
            has: 0,
            unsaid: 0,
        };
        // SAFETY: the argument is the struct this ioctl takes; it lives through the call.
        unsafe { abi::has(self.file.as_raw_fd(), &raw mut argument) }?;
        Ok((argument.has, argument.unsaid))
    }

    /// Fails with ENODATA where the layer has no page.
    pub fn read(&self, from: u64, into: &mut [u8]) -> io::Result<()> {
        self.file.read_exact_at(into, from)
    }
}

pub struct Incoming {
    file: File,
    layer: MemoryLayerName,
    size: Bytes,
}

impl Incoming {
    pub fn layer(&self) -> &MemoryLayerName {
        &self.layer
    }

    pub fn size(&self) -> u64 {
        self.size.0
    }

    pub fn write(&self, from: u64, data: &[u8]) -> io::Result<()> {
        self.file.write_all_at(data, from)
    }

    /// The pages the layer has so far: those of a server before this one that
    /// did not finish it, too.
    pub fn pages(&self) -> io::Result<Vec<Pages>> {
        pages_of(&self.file)
    }

    /// Tells the module which pages the layer will have, ahead of them, in
    /// order and apart. From then on a region may go over the layer, though
    /// it is not whole: a fault on a page still to come waits until it is
    /// written, and asks for it ([`Self::wanted`]). The layer takes whole
    /// pages only from then on, and those it has already stay as they are.
    pub fn expect(&self, runs: &[Pages]) -> io::Result<()> {
        let runs: Vec<abi::Pages> = runs.iter().map(Pages::encode).collect();
        let mut argument = abi::Expect {
            runs: runs.as_ptr().addr() as u64,
            count: runs.len() as u64,
        };
        // SAFETY: the argument is the struct this ioctl takes and points at count runs; both live through the call.
        unsafe { abi::expect(self.file.as_raw_fd(), &raw mut argument) }?;
        Ok(())
    }

    /// The pages faults wait for that nobody took yet, by their numbers in
    /// the layer; waits up to `within` when there are none. Refused once the
    /// layer is whole (`EPERM`) or forgotten (`ESTALE`).
    pub fn wanted(&self, within: Duration) -> io::Result<Vec<u64>> {
        let mut pages = [0u64; 256];
        let mut argument = abi::Wanted {
            pages: pages.as_mut_ptr().addr() as u64,
            capacity: pages.len() as u64,
            wait_ms: u64::try_from(within.as_millis()).unwrap_or(u64::MAX),
            count: 0,
        };
        // SAFETY: the argument is the struct this ioctl takes and points at pages, which has room for capacity of them; both live through the call.
        unsafe { abi::wanted(self.file.as_raw_fd(), &raw mut argument) }?;
        let count = usize::try_from(argument.count).map_err(|_| io::ErrorKind::InvalidData)?;
        Ok(pages[..count].to_vec())
    }

    /// Makes the layer whole: a page it does not have from then on is one it
    /// never had. One told ahead ([`Self::expect`]) is refused while any of
    /// the pages told lacks (`ENODATA`), and once it is forgotten (`ESTALE`),
    /// as every write of it is.
    pub fn finish(self) -> io::Result<()> {
        self.make_whole()
    }

    /// As [`Self::finish`], with the layer still held here: another thread
    /// may be waiting to be asked for its pages, and is let go.
    pub fn make_whole(&self) -> io::Result<()> {
        // SAFETY: finish takes no argument.
        unsafe { abi::finish(self.file.as_raw_fd()) }?;
        Ok(())
    }
}
