//! Raw FFmpeg 9 bindings generated at build time.
//! Link flags for libavformat/libavcodec/libavutil are emitted by build.rs.
#![allow(non_upper_case_globals)]
#![allow(non_camel_case_types)]
#![allow(non_snake_case)]
#![allow(dead_code)]
#![allow(clippy::all)]
#![allow(unnecessary_transmutes)]

include!(concat!(env!("OUT_DIR"), "/bindings.rs"));
