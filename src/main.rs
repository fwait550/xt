pub mod attributes;
pub mod cli;
pub mod config;
pub mod cursor;
pub mod graphics;
pub mod grid;
pub mod input;
pub mod model;
pub mod mouse;
pub mod palette;
pub mod parser;
pub mod paste;
pub mod render;
pub mod session;
pub mod terminal;
pub mod window;

fn main() {
    println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
}
