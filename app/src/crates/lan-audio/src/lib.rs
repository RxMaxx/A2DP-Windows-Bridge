//! PC audio link: PCM from one PC to another over UDP on the local network.
//!
//! A sending PC captures what it plays ([`Sender`], fed by its
//! [`CaptureSink`]) and sends raw s16 stereo in 5 ms packets to the PC with
//! the headphones ([`Receiver`]), which hands each sender's audio to a
//! [`PeerHandler`] and answers with a loss report once a second. The
//! datagrams are in [`wire`]. Nothing here knows the rest of the app.

#![forbid(unsafe_code)]

mod convert;
mod receive;
mod send;
pub mod wire;

pub use receive::{DEFAULT_PORT, MAX_PEERS, PeerHandler, PeerInfo, Receiver, ReceiverStats};
pub use send::{CaptureSink, Sender, SenderConfig, SenderStats};
