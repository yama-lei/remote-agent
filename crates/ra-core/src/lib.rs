//! remote agent core: everything `ra` and the herdr-app mod share.
//!
//! A coding agent runs on this computer; its file and shell tools are replaced
//! by an MCP server whose every call becomes an `hc` command on another machine.

pub mod acp;
pub mod admin_ui;
pub mod agents;
pub mod brain;
pub mod executor;
pub mod hc;
pub mod host;
pub mod machines;
pub mod mcp;
pub mod project;
pub mod remote;
pub mod serve;
pub mod sync;
pub mod tenant;
pub mod transport;
pub mod wire;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// A `Vec<String>` from anything that prints.
#[macro_export]
macro_rules! sv {
    ($($x:expr),* $(,)?) => { vec![$($x.to_string()),*] };
}

/// A word quoted for a POSIX shell.
pub fn sh_quote(s: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "@%+=:,./-_".contains(c);
    if !s.is_empty() && s.chars().all(safe) {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

pub fn sh_join(words: &[String]) -> String {
    words.iter().map(|w| sh_quote(w)).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting() {
        assert_eq!(sh_quote("a/b-c.d"), "a/b-c.d");
        assert_eq!(sh_quote("do x"), "'do x'");
        assert_eq!(sh_quote(""), "''");
        assert_eq!(sh_quote("it's"), "'it'\"'\"'s'");
        assert_eq!(sh_join(&sv!["a", "b c"]), "a 'b c'");
    }
}
