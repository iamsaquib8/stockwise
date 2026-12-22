//! `print!`, `println!` and `eprintln!` for the binary, with terminal control
//! characters removed.
//!
//! Declared first in `main.rs`, these macros shadow the standard ones, so text
//! from venues (errors, symbols, order ids) cannot send escape sequences to the
//! terminal from any command. Output stays valid JSON: `serde_json` already
//! escapes the ASCII control characters inside strings.
//!
//! The same macros also keep a closed pipe from panicking the program.

use std::io::{ErrorKind, Write};

/// Write `text` to `out`, ending the process quietly if the reader has gone away
/// (`stockwise vault ls | head`). The standard macros panic there instead.
pub fn write_stdout(out: &mut impl Write, text: &str) {
    if let Err(err) = out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        if err.kind() == ErrorKind::BrokenPipe {
            std::process::exit(0);
        }
        panic!("failed printing to stdout: {err}");
    }
}

/// Like [`write_stdout`] for stderr, but a closed stderr never ends the command:
/// it may still have work to save.
pub fn write_stderr(out: &mut impl Write, text: &str) {
    let _ = out.write_all(text.as_bytes());
}

/// Remove control characters except line breaks and tabs.
pub fn strip_controls(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

macro_rules! print {
    ($($t:tt)*) => {
        $crate::terminal::write_stdout(
            &mut ::std::io::stdout(),
            &$crate::terminal::strip_controls(&::std::format!($($t)*)),
        )
    };
}

macro_rules! println {
    () => {
        print!("\n")
    };
    ($($t:tt)*) => {{
        let mut line = $crate::terminal::strip_controls(&::std::format!($($t)*));
        line.push('\n');
        $crate::terminal::write_stdout(&mut ::std::io::stdout(), &line)
    }};
}

macro_rules! eprintln {
    () => {
        $crate::terminal::write_stderr(&mut ::std::io::stderr(), "\n")
    };
    ($($t:tt)*) => {{
        let mut line = $crate::terminal::strip_controls(&::std::format!($($t)*));
        line.push('\n');
        $crate::terminal::write_stderr(&mut ::std::io::stderr(), &line)
    }};
}

#[cfg(test)]
mod tests {
    use super::{strip_controls, write_stderr};

    struct Closed;

    impl std::io::Write for Closed {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_closed_stderr_is_ignored() {
        write_stderr(&mut Closed, "x");
    }

    #[test]
    fn removes_controls_and_keeps_text() {
        assert_eq!(
            strip_controls("\u{1b}[31mred\u{1b}[0m \u{7}\u{8}\u{7f}\u{9b}2Jx\ra\0"),
            "[31mred[0m 2Jxa"
        );
        let normal = "₹1,234.50 — naïve 注文 नमस्ते 👩‍💻\tx\n";
        assert_eq!(strip_controls(normal), normal);
    }

    #[test]
    fn macros_accept_the_standard_forms() {
        let name = "x";
        println!();
        println!("{name} {}", 1);
        eprintln!();
        eprintln!("{name:>3}");
        print!("{name} ");
    }
}
