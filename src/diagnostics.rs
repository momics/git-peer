use std::{fmt, io::IsTerminal};

#[derive(Debug)]
pub struct Diagnostic {
    message: String,
    hint: Option<String>,
    detail: Option<String>,
}

impl Diagnostic {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            hint: None,
            detail: None,
        }
    }

    pub fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// Add concise technical detail that is safe to show to the local user.
    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(&escape(&self.message))
    }
}

impl std::error::Error for Diagnostic {}

pub fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_control() || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') {
            escaped.extend(ch.escape_default());
        } else {
            escaped.push(ch);
        }
    }
    escaped
}

pub fn report(error: &anyhow::Error, verbose: bool) {
    let color = std::io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    eprintln!(
        "{} {}",
        if color {
            "\x1b[31merror:\x1b[0m"
        } else {
            "error:"
        },
        escape(&error.to_string())
    );
    if let Some(diagnostic) = error.downcast_ref::<Diagnostic>() {
        if let Some(hint) = &diagnostic.hint {
            for line in hint.lines() {
                eprintln!("{}", escape(line));
            }
        }
        if verbose && let Some(detail) = &diagnostic.detail {
            eprintln!("Detail: {}", escape(detail));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_terminal_controls_and_direction_overrides() {
        assert_eq!(
            escape("peer\n\x1b[2J\u{202e}name"),
            "peer\\n\\u{1b}[2J\\u{202e}name"
        );
    }
}
