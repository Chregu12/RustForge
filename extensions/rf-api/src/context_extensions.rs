/// Extensions for CommandContext to support verbosity and other convenience methods
///
/// This module provides extensions to CommandContext that are commonly needed
/// but don't belong in the core plugins crate.
use crate::verbosity::Verbosity;
use rf_plugins::CommandContext;

/// Extension methods for CommandContext
pub trait CommandContextExt {
    /// Extract and parse verbosity from command arguments
    fn verbosity(&self) -> Verbosity;

    /// Check if a flag is present in arguments
    fn has_flag(&self, flag: &str) -> bool;

    /// Read the first value supplied as `--name=value` or `--name value`.
    fn option(&self, name: &str) -> Option<String>;

    /// Return non-option tokens and all tokens after `--`. Without a schema,
    /// a separate value in `--name value` is also a positional token.
    fn positional_args(&self) -> Vec<String>;

    /// Return explicit `--name=value` pairs in order, including duplicates.
    fn named_args(&self) -> Vec<(String, String)>;
}

impl CommandContextExt for CommandContext {
    fn verbosity(&self) -> Verbosity {
        Verbosity::from_args(&self.args)
    }

    fn has_flag(&self, flag: &str) -> bool {
        self.args.as_slice().has_flag(flag)
    }

    fn option(&self, name: &str) -> Option<String> {
        self.args.as_slice().option(name)
    }

    fn positional_args(&self) -> Vec<String> {
        self.args.as_slice().positional_args()
    }

    fn named_args(&self) -> Vec<(String, String)> {
        self.args.as_slice().named_args()
    }
}

fn option_tokens(args: &[String]) -> impl Iterator<Item = &str> {
    args.iter()
        .map(String::as_str)
        .take_while(|arg| *arg != "--")
}

impl CommandContextExt for [String] {
    fn verbosity(&self) -> Verbosity {
        Verbosity::from_args(self)
    }

    fn has_flag(&self, flag: &str) -> bool {
        let name = flag.strip_prefix("--").unwrap_or(flag);
        !name.is_empty()
            && option_tokens(self).any(|arg| {
                let key = arg.split_once('=').map_or(arg, |(key, _)| key);
                key.strip_prefix("--") == Some(name) || (flag.starts_with('-') && key == flag)
            })
    }

    fn option(&self, name: &str) -> Option<String> {
        let name = name.strip_prefix("--").unwrap_or(name);
        if name.is_empty() {
            return None;
        }
        let mut args = option_tokens(self).peekable();
        while let Some(arg) = args.next() {
            if let Some(key) = arg.strip_prefix("--") {
                match key.split_once('=') {
                    Some((key, val)) if key == name => return Some(val.to_owned()),
                    None if key == name => {
                        if let Some(&val) = args
                            .peek()
                            .filter(|val| !val.starts_with('-') || **val == "-")
                        {
                            return Some(val.to_owned());
                        }
                    }
                    _ => {}
                }
            }
        }
        None
    }

    fn positional_args(&self) -> Vec<String> {
        let mut literal = false;
        self.iter()
            .filter(|arg| {
                if literal {
                    true
                } else if *arg == "--" {
                    literal = true;
                    false
                } else {
                    !arg.starts_with('-') || *arg == "-"
                }
            })
            .cloned()
            .collect()
    }

    fn named_args(&self) -> Vec<(String, String)> {
        option_tokens(self)
            .filter_map(|arg| arg.strip_prefix("--")?.split_once('='))
            .filter(|(key, _)| !key.is_empty())
            .map(|(key, val)| (key.to_owned(), val.to_owned()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn flag_names_are_exact_and_double_dash_marks_literal_arguments() {
        let args = [
            "force",
            "--forceful",
            "-v",
            "-",
            "--",
            "--force",
            "--tag=x",
            "--",
        ]
        .map(String::from);
        assert!(args.has_flag("--forceful"));
        assert!(args.has_flag("-v"));
        assert!(!args.has_flag("force"));
        assert!(args.option("tag").is_none());
        assert!(args.named_args().is_empty());
        assert_eq!(
            args.positional_args(),
            ["force", "-", "--force", "--tag=x", "--"]
        );
    }

    #[test]
    fn values_preserve_whitespace_equals_and_repetition() {
        let args = [
            "--out",
            "two words",
            "--tag=a=b",
            "--tag=",
            "--missing",
            "--dry-run",
        ]
        .map(String::from);
        assert_eq!(args.option("--out").as_deref(), Some("two words"));
        assert!(args.has_flag("tag"));
        assert_eq!(args.option("tag").as_deref(), Some("a=b"));
        assert_eq!(args.option("missing"), None);
        assert_eq!(args.option("dry-run"), None);
        assert_eq!(
            args.named_args(),
            [("tag".into(), "a=b".into()), ("tag".into(), "".into())]
        );
    }
}
