//! Reach transport building blocks.
//!
//! * [`fec`] – split encoded video frames into datagram-sized shards with Reed-Solomon parity,
//!   and reassemble/recover them on the receiver.

pub mod fec;
