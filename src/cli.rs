use std::borrow::Cow;
use std::path::PathBuf;

pub const HELP: &str = "\
Usage: xt [OPTIONS] [-- | -e] [COMMAND [ARG...]]
Open a Wayland terminal running COMMAND or $SHELL.

  -W, --window-size-chars COLSxROWS  Initial grid (default 90x28)
  -c, --config FILE                  Read FILE instead of $XDG_CONFIG_HOME/xt/xt.ini
  -f, --font FONT                    Font (default Monospace 12)
  -T, --title TITLE                  Initial window title (default xt)
  -D, --working-directory DIR        Start the command in DIR
  -t, --term TERM                    TERM (default xterm-256color)
  -H, --hold                         Keep the window after the command exits
  -m, --maximized                    Start maximized
  -F, --fullscreen                   Start fullscreen
  -h, --help                         Show this help
  -v, --version                      Show the version

Ctrl+Shift+C/V: copy/paste    Shift+PageUp/PageDown: history
Ctrl+Shift++/-: zoom          Ctrl+0: reset font size
";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Run(Box<Options>),
    Help,
    Version,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    pub cols: u16,
    pub rows: u16,
    pub font: String,
    pub title: String,
    pub directory: Option<PathBuf>,
    pub term: String,
    pub hold: bool,
    pub maximized: bool,
    pub fullscreen: bool,
    pub command: Vec<String>,
    pub config_path: Option<PathBuf>,
    pub config: crate::config::Config,
    pub font_override: bool,
}

impl Default for Options {
    fn default() -> Self {
        let config = crate::config::Config::default();
        Self {
            cols: 90,
            rows: 28,
            font: config.font.clone(),
            title: "xt".to_owned(),
            directory: None,
            term: "xterm-256color".to_owned(),
            hold: false,
            maximized: false,
            fullscreen: false,
            command: Vec::new(),
            config_path: None,
            config,
            font_override: false,
        }
    }
}

impl Options {
    pub fn load_config(&mut self) -> Result<(), String> {
        let config = crate::config::Config::load(self.config_path.as_deref())?;
        if !self.font_override {
            self.font.clone_from(&config.font);
        }
        self.config = config;
        Ok(())
    }
}

fn parse_size(value: &str) -> Option<(u16, u16)> {
    let (cols, rows) = value.split_once('x')?;
    let cols = cols.parse::<u16>().ok()?;
    let rows = rows.parse::<u16>().ok()?;
    ((1..=1024).contains(&cols) && (1..=512).contains(&rows)).then_some((cols, rows))
}

fn take_value<'a>(
    name: &str,
    inline: Option<&'a str>,
    args: &mut impl Iterator<Item = String>,
) -> Result<Cow<'a, str>, String> {
    match inline {
        Some(value) if !value.is_empty() => Ok(Cow::Borrowed(value)),
        Some(_) => Err(format!("missing value for {name}")),
        None => match args.next() {
            Some(value) if !value.is_empty() => Ok(Cow::Owned(value)),
            _ => Err(format!("missing value for {name}")),
        },
    }
}

pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Action, String> {
    let mut args = args.into_iter();
    let mut options = Options::default();

    while let Some(arg) = args.next() {
        if !arg.starts_with('-') {
            options.command.push(arg);
            options.command.extend(args);
            return Ok(Action::Run(Box::new(options)));
        }

        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (arg.as_str(), None),
        };
        let takes_value = matches!(
            name,
            "-W" | "--window-size-chars"
                | "-c"
                | "--config"
                | "-f"
                | "--font"
                | "-T"
                | "--title"
                | "-D"
                | "--working-directory"
                | "-t"
                | "--term"
        );
        if !takes_value && inline.is_some() {
            return Err(format!("unknown option: {arg}"));
        }

        match name {
            "-W" | "--window-size-chars" => {
                let value = take_value(name, inline, &mut args)?;
                let (cols, rows) = parse_size(&value)
                    .ok_or_else(|| format!("invalid window size: {value} (expected COLSxROWS)"))?;
                options.cols = cols;
                options.rows = rows;
            }
            "-c" | "--config" => {
                let value = take_value(name, inline, &mut args)?;
                options.config_path = Some(PathBuf::from(value.into_owned()));
            }
            "-f" | "--font" => {
                options.font = take_value(name, inline, &mut args)?.into_owned();
                options.font_override = true;
            }
            "-T" | "--title" => options.title = take_value(name, inline, &mut args)?.into_owned(),
            "-D" | "--working-directory" => {
                let value = take_value(name, inline, &mut args)?;
                options.directory = Some(PathBuf::from(value.into_owned()));
            }
            "-t" | "--term" => options.term = take_value(name, inline, &mut args)?.into_owned(),
            "-H" | "--hold" => options.hold = true,
            "-m" | "--maximized" => {
                options.maximized = true;
                options.fullscreen = false;
            }
            "-F" | "--fullscreen" => {
                options.fullscreen = true;
                options.maximized = false;
            }
            "-h" | "--help" => return Ok(Action::Help),
            "-v" | "--version" => return Ok(Action::Version),
            "-e" => {
                options.command = args.collect();
                if options.command.is_empty() {
                    return Err("missing command after -e".to_owned());
                }
                return Ok(Action::Run(Box::new(options)));
            }
            "--" => {
                options.command = args.collect();
                return Ok(Action::Run(Box::new(options)));
            }
            _ => return Err(format!("unknown option: {arg}")),
        }
    }

    Ok(Action::Run(Box::new(options)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_args(args: &[&str]) -> Result<Action, String> {
        parse(args.iter().map(|arg| (*arg).to_owned()))
    }

    fn run(args: &[&str]) -> Options {
        match parse_args(args) {
            Ok(Action::Run(options)) => *options,
            other => panic!("expected Run, got {other:?}"),
        }
    }

    #[test]
    fn defaults_and_help_text() {
        assert_eq!(parse_args(&[]), Ok(Action::Run(Box::default())));
        let options = run(&[]);
        assert_eq!((options.cols, options.rows), (90, 28));
        assert_eq!(options.font, "Monospace 12");
        assert_eq!(options.title, "xt");
        assert_eq!(options.term, "xterm-256color");
        assert!(!options.hold && !options.maximized && !options.fullscreen);
        assert!(options.command.is_empty());
        assert_eq!(options.config, crate::config::Config::default());
        assert_eq!(options.config_path, None);
        assert!(!options.font_override);
        assert!(HELP.starts_with("Usage: xt "));
        for text in [
            "Wayland",
            "-c, --config FILE",
            "--fullscreen",
            "Ctrl+Shift+C/V: copy/paste",
            "Shift+PageUp/PageDown: history",
            "Ctrl+Shift++/-: zoom",
            "Ctrl+0: reset font size",
        ] {
            assert!(HELP.contains(text), "{text}");
        }
    }

    #[test]
    fn parses_options() {
        let options = run(&[
            "-W",
            "80x24",
            "--font=Iosevka Term 14",
            "-T=Build",
            "--working-directory",
            "/tmp/work",
            "-t",
            "vt100",
            "-H",
            "--maximized",
        ]);
        assert_eq!((options.cols, options.rows), (80, 24));
        assert_eq!(options.font, "Iosevka Term 14");
        assert_eq!(options.title, "Build");
        assert_eq!(options.directory, Some(PathBuf::from("/tmp/work")));
        assert_eq!(options.term, "vt100");
        assert!(options.hold && options.maximized && !options.fullscreen);
        assert!(options.command.is_empty());
        assert!(options.font_override);

        let options = run(&["--window-size-chars=1024x512", "-f", "Mono 10"]);
        assert_eq!((options.cols, options.rows), (1024, 512));
        assert_eq!(options.font, "Mono 10");
        assert!(options.font_override);

        let options = run(&["-W", "1x1"]);
        assert_eq!((options.cols, options.rows), (1, 1));

        let options = run(&["-c", "missing.ini"]);
        assert_eq!(options.config_path, Some(PathBuf::from("missing.ini")));
        assert_eq!(options.config, crate::config::Config::default());
        let options = run(&["--config=/tmp/xt.ini"]);
        assert_eq!(options.config_path, Some(PathBuf::from("/tmp/xt.ini")));

        let options = run(&[
            "--title",
            "T",
            "--term=vt220",
            "--hold",
            "--fullscreen",
            "-D",
            "rel",
        ]);
        assert_eq!(options.title, "T");
        assert_eq!(options.term, "vt220");
        assert_eq!(options.directory, Some(PathBuf::from("rel")));
        assert!(options.hold && options.fullscreen && !options.maximized);
    }

    #[test]
    fn command_passthrough_and_separators() {
        let options = run(&[
            "--window-size-chars=80x24",
            "-H",
            "-e",
            "sh",
            "-c",
            "echo --help",
        ]);
        assert_eq!(options.command, ["sh", "-c", "echo --help"]);
        assert_eq!((options.cols, options.rows, options.hold), (80, 24, true));

        let options = run(&["sh", "-c", "echo --help", "-W", "1x1"]);
        assert_eq!(options.command, ["sh", "-c", "echo --help", "-W", "1x1"]);

        assert_eq!(run(&["--", "-e", "--help"]).command, ["-e", "--help"]);
        assert_eq!(run(&["-e", "--"]).command, ["--"]);
        assert!(run(&["--"]).command.is_empty());
    }

    #[test]
    fn window_state_and_early_actions() {
        let options = run(&["-m", "-F"]);
        assert!(options.fullscreen && !options.maximized);
        let options = run(&["-F", "-m"]);
        assert!(options.maximized && !options.fullscreen);

        assert_eq!(parse_args(&["-h"]), Ok(Action::Help));
        assert_eq!(parse_args(&["--version"]), Ok(Action::Version));
        assert_eq!(parse_args(&["-v"]), Ok(Action::Version));
        assert_eq!(parse_args(&["-H", "--help", "--unknown"]), Ok(Action::Help));
        assert_eq!(run(&["cmd", "--help"]).command, ["cmd", "--help"]);
    }

    #[test]
    fn load_config_merges_font_and_honors_cli_override() {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "xt-cli-config-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("xt.ini");
        std::fs::write(&path, "[main]\nfont=Config Font\n[cursor]\nblink=no\n").unwrap();
        let arg = path.to_string_lossy().into_owned();

        let mut options = run(&["-c", arg.as_str()]);
        options.load_config().unwrap();
        assert_eq!(options.font, "Config Font");
        assert_eq!(options.config.font, "Config Font");
        assert!(!options.config.cursor.blink);

        let mut options = run(&["-c", arg.as_str(), "-f", "CLI Font"]);
        options.load_config().unwrap();
        assert_eq!(options.font, "CLI Font");
        assert_eq!(options.config.font, "Config Font");

        let missing = dir.join("missing.ini");
        let missing_arg = missing.to_string_lossy().into_owned();
        let mut options = run(&["-c", missing_arg.as_str()]);
        let err = options.load_config().unwrap_err();
        assert!(err.contains(&missing_arg), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_bad_input() {
        for size in [
            "0x24", "80x0", "1025x24", "80x513", "80", "80x", "x24", "80X24", "65536x24",
        ] {
            let err = parse_args(&["-W", size]).unwrap_err();
            assert!(err.contains("invalid window size"), "{err}");
        }
        assert!(parse_args(&["-W"]).is_err());
        assert!(parse_args(&["--font="]).is_err());
        assert!(parse_args(&["-T", ""]).is_err());
        assert!(parse_args(&["-e"]).is_err());
        assert!(parse_args(&["-e=sh"]).is_err());
        assert!(parse_args(&["--=x"]).is_err());
        assert!(parse_args(&["--server"]).is_err());
        assert!(parse_args(&["-c"]).unwrap_err().contains("missing value"));
        assert!(
            parse_args(&["--config="])
                .unwrap_err()
                .contains("missing value")
        );
        assert!(parse_args(&["-H=1"]).is_err());
        assert!(parse_args(&["-W80x24"]).is_err());
        assert!(parse_args(&["--help=1"]).is_err());
    }
}
