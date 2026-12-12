//! Provider-free worker result handling.
//!
//! All operations in this module run git subprocesses and filesystem I/O.
//! Call them from a blocking worker, never from the render loop.

pub mod landing;
