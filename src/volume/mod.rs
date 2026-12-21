//! Volume server: stores the blobs in append-only segment files, which are
//! also its log (see [`blob`]).

pub mod blob;
pub mod grpc;
pub mod server;

pub use server::VolumeServer;
