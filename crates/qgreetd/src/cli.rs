//! Command-line parsing for the supervisor (`qgreetd [--windowed] [--render PATH]
//! [--config PATH] [--once]`). Unknown flags are logged and ignored: a bad flag
//! must never stop the desktop from appearing.

use std::path::PathBuf;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Args {
    pub windowed: bool,
    pub render: Option<PathBuf>,
    pub config: Option<PathBuf>,
    pub once: bool,
}

impl Args {
    pub fn parse(arguments: impl IntoIterator<Item = String>) -> Self {
        let arguments: Vec<String> = arguments.into_iter().collect();
        let mut args = Self::default();
        let mut index = 0;
        while let Some(argument) = arguments.get(index) {
            match argument.as_str() {
                "--windowed" => {
                    args.windowed = true;
                    index += 1;
                }
                "--once" => {
                    args.once = true;
                    index += 1;
                }
                "--render" => {
                    let value = take_value(&arguments, index, "--render");
                    let present = value.is_some();
                    args.render = value;
                    index += if present { 2 } else { 1 };
                }
                "--config" => {
                    let value = take_value(&arguments, index, "--config");
                    let present = value.is_some();
                    args.config = value;
                    index += if present { 2 } else { 1 };
                }
                other => {
                    tracing::warn!(argument = other, "ignoring unknown argument");
                    index += 1;
                }
            }
        }
        args
    }
}

fn take_value(arguments: &[String], index: usize, flag: &str) -> Option<PathBuf> {
    match arguments.get(index + 1) {
        Some(value) if !value.starts_with("--") => Some(PathBuf::from(value)),
        _ => {
            tracing::warn!(flag, "missing value; using the default");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Args;
    use std::path::PathBuf;

    #[test]
    fn parses_documented_flags() {
        let args = Args::parse(
            ["--windowed", "--render", "/r", "--config", "/c", "--once"]
                .into_iter()
                .map(String::from),
        );
        assert!(args.windowed);
        assert!(args.once);
        assert_eq!(args.render, Some(PathBuf::from("/r")));
        assert_eq!(args.config, Some(PathBuf::from("/c")));
    }

    #[test]
    fn missing_values_and_unknown_flags_are_ignored() {
        let args = Args::parse(
            ["--render", "--once", "--wat"]
                .into_iter()
                .map(String::from),
        );
        assert_eq!(args.render, None, "--once is not a path value");
        assert!(args.once);
    }
}
