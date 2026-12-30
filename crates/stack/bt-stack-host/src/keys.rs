//! The link keys: one store, asked by the stack's thread when a device
//! authenticates and by the calls of `Pairing`. That thread also stores them,
//! while other headphones may play, so the files are written on the thread of
//! the [`Saver`]. The calls that change keys for a user wait for it
//! ([`Keys::wait_saved`]).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use bt_api::store::LinkKeyStore;
use bt_api::{LeAddr, addr_str};
use bt_stack::BdAddr;
use bt_store::link_keys::{self, FileLinkKeyStore};
use bt_store::saver::Saver;

use crate::bonds::Bonds;
use crate::state::{Addr, lock};

/// Of this run only
#[derive(Default)]
struct Memory(Vec<(Addr, [u8; 16], i32)>);

impl LinkKeyStore for Memory {
    fn get(&mut self, addr: &Addr) -> Option<([u8; 16], i32)> {
        self.0.iter().find(|k| k.0 == *addr).map(|k| (k.1, k.2))
    }

    fn put(&mut self, addr: &Addr, key: &[u8; 16], key_type: i32) {
        self.delete(addr);
        self.0.push((*addr, *key, key_type));
    }

    fn delete(&mut self, addr: &Addr) {
        self.0.retain(|k| k.0 != *addr);
    }

    fn at(&self, index: usize) -> Option<(Addr, [u8; 16], i32)> {
        self.0.get(index).copied()
    }
}

#[derive(Clone)]
pub struct Keys {
    /// The file all adapters share
    file: Option<Arc<Path>>,
    store: Arc<Mutex<Box<dyn LinkKeyStore + Send>>>,
    /// Writes the files; None: a change waits until they are written
    saver: Option<Arc<Saver>>,
}

impl Keys {
    pub fn new(file: Option<PathBuf>, saver: Option<Arc<Saver>>) -> Keys {
        let store: Box<dyn LinkKeyStore + Send> = match &file {
            Some(f) => Box::new(FileLinkKeyStore::open(f).saved_by(saver.clone())),
            None => Box::<Memory>::default(),
        };
        Keys { file: file.map(Into::into), store: Arc::new(Mutex::new(store)), saver }
    }

    /// The adapter's address is known: its own keys from now on
    pub fn open_for_adapter(&self, local: Addr) {
        if let Some(file) = &self.file {
            let own = FileLinkKeyStore::open_for_adapter(file, &local);
            *lock(&self.store) = Box::new(own.saved_by(self.saver.clone()));
        }
    }

    /// The changes so far are on the disk after this. Not for a thread that
    /// paces audio.
    pub fn wait_saved(&self) {
        if let Some(saver) = &self.saver {
            saver.wait();
        }
    }

    /// Works on the store. The stack's thread may wait for it meanwhile:
    /// nothing slow, and no call of the stack.
    pub fn with<R>(&self, f: impl FnOnce(&mut dyn LinkKeyStore) -> R) -> R {
        f(&mut **lock(&self.store))
    }

    /// Drops the key from this adapter's file and every other one's, and
    /// waits for the disk
    pub fn forget(&self, addr: Addr, local: Option<Addr>) {
        self.with(|k| k.delete(&addr));
        self.wait_saved();
        if let Some(file) = self.file.as_deref() {
            let held = local.map(|l| link_keys::adapter_file(file, &l));
            link_keys::forget_except(file, Some(held.as_deref().unwrap_or(file)), &addr);
        }
    }
}

/// The link keys as the stack has them: a new one means new LE keys too
pub struct StackKeys {
    pub keys: Keys,
    pub bonds: Bonds,
}

impl bt_stack::KeyStore for StackKeys {
    fn link_key(&mut self, addr: BdAddr) -> Option<[u8; 16]> {
        self.keys.with(|k| k.get(&addr.0)).map(|k| k.0)
    }

    fn store(&mut self, addr: BdAddr, key: [u8; 16], key_type: u8) {
        tracing::info!("new link key from pairing with {} (type {key_type})", addr_str(&addr.0));
        self.keys.with(|k| k.put(&addr.0, &key, key_type.into()));
        self.bonds.on_paired(addr.0);
    }

    fn le_key(&mut self, peer: bt_stack::LeAddr, ediv: u16, rand: [u8; 8]) -> Option<[u8; 16]> {
        let peer = LeAddr { addr: peer.addr.0, addr_type: u8::from(peer.random) };
        let bond = self.bonds.key_for(&self.bonds.resolve(&peer).unwrap_or(peer))?;
        ((bond.ediv, bond.rand) == (ediv, rand)).then_some(bond.ltk)
    }
}
