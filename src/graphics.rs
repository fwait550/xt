//! Kitty graphics store, one per terminal screen. The only data retained
//! between APCs of a transfer is the first command and decoded payload.

pub mod animation;
pub mod command;
pub mod pixels;
pub mod placeholder;
pub mod placement;

use command::Command;
pub use placement::Layer;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Error {
    Unsupported,
    TooLarge,
    NoSpace,
    NoImage,
    NoParent,
    Cycle,
    TooDeep,
    Malformed,
    Image(&'static str),
}

impl Error {
    fn message(self, _command: &Command) -> &'static str {
        match self {
            Error::Unsupported => "EINVAL:Unsupported image encoding",
            Error::TooLarge => "EFBIG:Image too large",
            Error::NoSpace => "ENOSPC:Image storage quota exceeded",
            Error::NoImage => "ENOENT:Image or frame not found",
            Error::NoParent => "ENOPARENT:Parent placement not found",
            Error::Cycle => "ECYCLE:Placement cycle",
            Error::TooDeep => "ETOODEEP:Placement chain too deep",
            Error::Malformed => "EINVAL:Invalid graphics command or data",
            Error::Image(message) => message,
        }
    }
}
