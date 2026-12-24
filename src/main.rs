mod app;
mod attributes;
#[cfg(test)]
mod bench;
mod cli;
mod config;
mod cursor;
mod graphics;
mod grid;
mod input;
mod model;
mod mouse;
mod palette;
mod parser;
mod paste;
#[cfg(test)]
mod pty_layers;
mod render;
mod session;
mod terminal;
mod theme;
mod window;

use std::process::ExitCode;

fn parse_args() -> Result<cli::Action, String> {
    let args = std::env::args_os()
        .skip(1)
        .map(|arg| {
            arg.into_string()
                .map_err(|_| "argument is not valid UTF-8".to_owned())
        })
        .collect::<Result<Vec<_>, _>>()?;
    cli::parse(args)
}

fn main() -> ExitCode {
    let action = match parse_args() {
        Ok(action) => action,
        Err(err) => {
            eprintln!("xt: {err}");
            eprint!("{}", cli::HELP);
            return ExitCode::from(2);
        }
    };
    match action {
        cli::Action::Help => {
            print!("{}", cli::HELP);
            ExitCode::SUCCESS
        }
        cli::Action::Version => {
            println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        cli::Action::Run(mut options) => {
            if let Err(err) = options.load_config() {
                eprintln!("xt: {err}");
                return ExitCode::from(2);
            }
            match app::run(*options) {
                Ok(status) => ExitCode::from(status),
                Err(err) => {
                    eprintln!("xt: {err}");
                    ExitCode::from(1)
                }
            }
        }
    }
}
