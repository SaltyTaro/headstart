use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use virtax_host_module::{
    Incoming, MemoryLayerName, NoSuchLayer, Outgoing, OutgoingFailure, PAGE, Pages, Storage,
};
use virtax_machine::Bytes;

use crate::engine::{Beneath, Have, PageSink, PageSource};

pub trait Module: Send + Sync {
    fn outgoing(&self, layer: &MemoryLayerName) -> io::Result<Box<dyn PageSource>>;
    /// Whether the layer is here, all of it.
    fn is_whole(&self, layer: &MemoryLayerName) -> bool;
    /// A layer to read some pages of, all of it here or what has come of it so
    /// far: what it has is not listed, which takes long of a large one.
    fn beneath(&self, layer: &MemoryLayerName) -> io::Result<Box<dyn Beneath>>;
    fn incoming(&self, layer: &MemoryLayerName) -> io::Result<Box<dyn PageSink>>;
}

pub struct HostModule {
    device: PathBuf,
}

impl HostModule {
    pub fn at(device: PathBuf) -> Self {
        Self { device }
    }

    fn storage(&self) -> io::Result<Storage> {
        Storage::open_at(&self.device)
    }
}

pub fn module() -> Arc<dyn Module> {
    Arc::new(HostModule::at(PathBuf::from(virtax_host_module::STORAGE)))
}

fn refused(failure: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, failure.to_string())
}

struct Out {
    layer: Outgoing,
    pages: Vec<Pages>,
}

impl PageSource for Out {
    fn pages(&self) -> Vec<Pages> {
        self.pages.clone()
    }

    fn read(&self, from: u64, into: &mut [u8]) -> io::Result<()> {
        self.layer.read(from, into)
    }
}

struct Under(Outgoing);

impl Beneath for Under {
    fn have(&self, first: u64) -> io::Result<Have> {
        let (has, unsaid) = self.0.has(first)?;
        Ok(Have { has, unsaid })
    }

    fn read(&self, from: u64, into: &mut [u8]) -> io::Result<()> {
        self.0.read(from, into)
    }
}

struct In(Incoming);

impl PageSink for In {
    fn write(&self, from: u64, data: &[u8]) -> io::Result<()> {
        self.0.write(from, data)
    }

    fn finish(&self) -> io::Result<()> {
        self.0.make_whole()
    }

    fn expect(&self, pages: &[Pages]) -> io::Result<bool> {
        match self.0.expect(pages) {
            Ok(()) => Ok(true),
            // A host module of a build before takes no pages told ahead.
            Err(error) if error.raw_os_error() == Some(libc::ENOTTY) => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn held(&self) -> io::Result<Vec<Pages>> {
        self.0.pages()
    }

    fn wanted(&self, within: Duration) -> io::Result<Vec<Pages>> {
        let pages = self.0.wanted(within)?.into_iter();
        Ok(pages
            .map(|page| Pages {
                from: Bytes(page * PAGE),
                size: Bytes(PAGE),
            })
            .collect())
    }
}

impl Module for HostModule {
    fn outgoing(&self, layer: &MemoryLayerName) -> io::Result<Box<dyn PageSource>> {
        let layer = self
            .storage()?
            .outgoing(layer)?
            .map_err(|failure: OutgoingFailure| refused(failure))?;
        let pages = layer.pages()?;
        Ok(Box::new(Out { layer, pages }))
    }

    fn is_whole(&self, layer: &MemoryLayerName) -> bool {
        let opened = self.storage().and_then(|storage| storage.outgoing(layer));
        matches!(opened, Ok(Ok(_)))
    }

    fn beneath(&self, layer: &MemoryLayerName) -> io::Result<Box<dyn Beneath>> {
        let layer = self
            .storage()?
            .partly(layer)?
            .map_err(|failure: OutgoingFailure| refused(failure))?;
        Ok(Box::new(Under(layer)))
    }

    fn incoming(&self, layer: &MemoryLayerName) -> io::Result<Box<dyn PageSink>> {
        let incoming = self
            .storage()?
            .incoming(layer)?
            .map_err(|failure: NoSuchLayer| refused(failure))?;
        Ok(Box::new(In(incoming)))
    }
}
