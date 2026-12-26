//! Keeps the program under test away from the internet.

use std::process::Command;

/// Send every request to a proxy that does not exist. The proxy settings of the person who runs the
/// test go first: a `NO_PROXY` would lead around it.
pub fn offline(command: &mut Command) -> &mut Command {
    for name in ["ALL_PROXY", "HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY"] {
        command.env_remove(name);
        command.env_remove(name.to_lowercase());
    }
    command.env("HTTPS_PROXY", "http://127.0.0.1:1")
}
