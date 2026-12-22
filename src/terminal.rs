//! `print!`, `println!` and `eprintln!` for the binary, with terminal control
//! characters removed.
//!
//! Declared first in `main.rs`, these macros shadow the standard ones, so text
//! from venues (errors, symbols, order ids) cannot send escape sequences to the
//! terminal from any command. Output stays valid JSON: `serde_json` already
//! escapes the ASCII control characters inside strings.

/// Remove control characters except line breaks and tabs.
pub fn strip_controls(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

macro_rules! print {
    ($($t:tt)*) => {
        ::std::print!("{}", $crate::terminal::strip_controls(&::std::format!($($t)*)))
    };
}

macro_rules! println {
    () => {
        ::std::println!()
    };
    ($($t:tt)*) => {
        ::std::println!("{}", $crate::terminal::strip_controls(&::std::format!($($t)*)))
    };
}

macro_rules! eprintln {
    () => {
        ::std::eprintln!()
    };
    ($($t:tt)*) => {
        ::std::eprintln!("{}", $crate::terminal::strip_controls(&::std::format!($($t)*)))
    };
}

#[cfg(test)]
mod tests {
    use super::strip_controls;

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
