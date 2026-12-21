//! Reach transport building blocks.
//!
//! * [`fec`] – split encoded video frames into datagram-sized shards with Reed-Solomon parity,
//!   and reassemble/recover them on the receiver.
//! * [`ticket`] – human-copyable `reach1:...` connection codes carrying EndpointId + addresses.
//! * [`discovery`] – lightweight UDP LAN auto-discovery on port 49872.

//! * [`abr`] – adaptive bitrate + FEC parity scaling + built-in network impairment simulator.
//! * [`hosts`] – persistent saved hosts list and per-host stream preferences.
//! * [`relay`] – custom self-hosted `iroh-relay` URL validation and persistent settings.
//! * [`trust`] – persistent trusted device store, one-time PIN pairing sessions, and `reachpair1:` QR tickets.

pub mod abr;
pub mod apps;
pub mod discovery;
pub mod fec;
pub mod hosts;
pub mod reconnect;
pub mod relay;
pub mod ticket;
pub mod trust;
pub mod update;
pub mod wol;
