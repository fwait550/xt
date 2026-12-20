//! Kitty graphics store, one per terminal screen. The only data retained
//! between APCs of a transfer is the first command and decoded payload.

pub mod pixels;
