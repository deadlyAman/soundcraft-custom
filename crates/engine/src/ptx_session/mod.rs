//! Reading the objects of a ptx session out of its block tree ([`crate::ptx_blocks`]), one module
//! per area, each decoder going by the block's content type and version. This is replacing the
//! parsing in [`crate::ptx`] area by area; what is here:
//! - [`media`]: the audio file list and the audio clip list.
//! - [`playlists`]: what is placed on them (clips and fades).
//! - [`tracks`]: which mixer track belongs to which listed track.
//!
//! Routing, busses, inserts, plugin settings, automation, tempo and colours are still read by
//! [`crate::ptx`].

pub mod media;
pub mod playlists;
pub mod tracks;
