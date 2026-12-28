//! Shared definitions for the Shelter protocol, a jj-native sync protocol.
//!
//! This crate contains everything both ends of a connection must agree on:
//!
//! * [`pb`]: protobuf messages generated from `proto/shelter/v1/*.proto`
//!   (API messages, the decoded object model, server storage records).
//! * [`git`]: the `git` object format: object IDs, and decoders that derive
//!   jj metadata from raw Git commit and tree objects exactly like jj's Git
//!   backend.
//! * [`pack`]: the streaming pack format and its zstd / zstd-delta codecs.
//! * [`walk`]: the object planner that decides which objects a sender has to
//!   transmit for a set of commits, and which delta base to use for each.
//! * [`flake_lock`] and [`pins`]: a bounded reader of the lock files of Nix flakes, for the server and
//!   the CI runner.
//! * [`refs`], [`http`] and [`byte_lru`]: small helpers and constants.
//! * [`rest`]: the request and response types of the JSON REST API that clients use.
//!
//! It does not depend on jj-lib: the protocol is defined by its own messages and
//! object formats, not by jj's (unstable) library API. The server uses jj-lib
//! for project reads; this crate stays independent for the protocol's sake.

pub mod byte_lru;
pub mod flake_lock;
mod follows;
pub mod git;
pub mod host_pattern;
pub mod http;
pub mod ids;
pub mod pack;
pub mod pins;
pub mod refs;
pub mod rest;
pub mod runner;
pub mod toml_text;
pub mod varint;
pub mod walk;

/// Generated protobuf messages (package `shelter.v1`).
#[allow(clippy::all, missing_docs)]
pub mod pb {
    include!(concat!(env!("OUT_DIR"), "/shelter.v1.rs"));

    /// The encoded `FileDescriptorSet` of these messages, for reflection.
    pub const FILE_DESCRIPTOR_SET: &[u8] =
        include_bytes!(concat!(env!("OUT_DIR"), "/file_descriptor_set.bin"));
}

pub use ids::ObjectKind;

/// The protocol (API) version implemented by this crate.
pub const PROTOCOL_VERSION: u32 = 1;
