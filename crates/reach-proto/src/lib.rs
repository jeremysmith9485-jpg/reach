//! Reach wire protocol.
//!
//! Two kinds of traffic share one QUIC (iroh) connection:
//!
//! * [`datagram`] – unreliable, latency-critical data (video shards, audio, mouse motion).
//!   Hand-encoded little-endian binary so the hot path never allocates or runs a serializer.
//! * [`control`] – reliable, ordered messages on QUIC streams (handshake, keys/buttons,
//!   cursor shapes, resize, mode changes). Length-prefixed `postcard`.

pub mod control;
pub mod datagram;

/// Bumped on any incompatible wire change. Peers exchange it in the handshake.
pub const PROTOCOL_VERSION: u16 = 0;

/// QUIC ALPN identifier for Reach sessions.
pub const ALPN: &[u8] = b"reach/0";
