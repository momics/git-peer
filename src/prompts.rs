use std::io::{self, IsTerminal, Write};

use anyhow::{Context, Result, ensure};

pub fn interactive() -> bool {
    io::stdin().is_terminal() && io::stderr().is_terminal()
}

pub fn ask(prompt: &str) -> Result<String> {
    eprint!("{prompt}");
    io::stderr().flush()?;
    let mut answer = String::new();
    ensure!(io::stdin().read_line(&mut answer)? != 0, "cancelled");
    Ok(answer.trim().to_owned())
}

pub fn select<'a>(question: &str, values: &[&'a str]) -> Result<&'a str> {
    eprintln!("{question}");
    for (number, value) in values.iter().enumerate() {
        eprintln!("  {}  {value}", number + 1);
    }
    let choice = ask("Choose a number, or press Enter to cancel: ")?;
    let choice = choice
        .parse::<usize>()
        .ok()
        .and_then(|index| index.checked_sub(1))
        .and_then(|index| values.get(index))
        .copied();
    choice.context("no selection made")
}

pub fn confirm(question: &str) -> Result<()> {
    let answer = ask(&format!("{question} [y/N] "))?;
    ensure!(
        matches!(answer.as_str(), "y" | "Y" | "yes" | "YES"),
        "cancelled"
    );
    Ok(())
}
