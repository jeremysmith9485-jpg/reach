//! Reach transport building blocks.
//!
//! * [`fec`] – split encoded video frames into datagram-sized shards with Reed-Solomon parity,
//!   and reassemble/recover them on the receiver.
//! * [`ticket`] – human-copyable `reach1:...` connection codes carrying EndpointId + addresses.
//! * [`discovery`] – lightweight UDP LAN auto-discovery on port 49872.

pub mod abr;
pub mod discovery;
pub mod fec;
pub mod ticket;
