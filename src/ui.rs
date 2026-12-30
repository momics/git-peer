use std::collections::BTreeSet;
use std::env;
use std::io::{self, IsTerminal};
use std::os::fd::AsRawFd;
use std::path::Path;

use clap::builder::Styles;
use clap::builder::styling::{AnsiColor, Effects};

use crate::config::{Config, Permission, Repo};

#[derive(Clone, Copy)]
pub struct Output {
    pretty: bool,
    quiet: bool,
    verbose: bool,
}

impl Output {
    pub fn new(plain: bool, quiet: bool, verbose: bool) -> Self {
        Self {
            pretty: !plain && io::stdout().is_terminal(),
            quiet,
            verbose,
        }
    }

    pub fn pretty(self) -> bool {
        self.pretty
    }
    pub fn quiet(self) -> bool {
        self.quiet
    }
    pub fn verbose(self) -> bool {
        self.verbose
    }
}

fn color() -> bool {
    io::stdout().is_terminal()
        && env::var_os("NO_COLOR").is_none()
        && env::var_os("TERM").as_deref() != Some("dumb".as_ref())
}

pub fn help_styles() -> Styles {
    if !color() {
        return Styles::plain();
    }
    Styles::styled()
        .header(Effects::BOLD.into())
        .usage(Effects::BOLD.into())
        .literal(AnsiColor::Cyan.on_default())
        .error(AnsiColor::Red.on_default().effects(Effects::BOLD))
}

fn styled(text: &str, sgr: &str, color: bool) -> String {
    if color {
        format!("\x1b[{sgr}m{text}\x1b[0m")
    } else {
        text.to_owned()
    }
}

pub fn heading(text: &str) -> String {
    styled(text, "1", color())
}

pub fn command(text: &str) {
    println!("  {}", styled(text, "36", color()));
}

pub fn escaped(value: &str) -> String {
    let mut result = String::with_capacity(value.len());
    for ch in value.chars() {
        if ch.is_control() || matches!(ch, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}') {
            result.extend(ch.escape_default());
        } else {
            result.push(ch);
        }
    }
    result
}

pub fn shell_quote(value: &str) -> String {
    format!("'{}'", escaped(value).replace('\'', "'\\''"))
}

pub fn display_path(path: &Path) -> String {
    if let Some(home) = env::var_os("HOME")
        && let Ok(relative) = path.strip_prefix(home)
    {
        if relative.as_os_str().is_empty() {
            return "~".into();
        }
        return format!("~/{}", escaped(&relative.to_string_lossy()));
    }
    escaped(&path.to_string_lossy())
}

pub fn repo_add_command() -> String {
    let Some(root) = crate::checkout_root(None) else {
        return "git peer repo add <path>".into();
    };
    if env::current_dir()
        .ok()
        .and_then(|path| path.canonicalize().ok())
        == root.canonicalize().ok()
        && root.exists()
    {
        return "git peer repo add .".into();
    }
    format!("git peer repo add {}", shell_quote(&root.to_string_lossy()))
}

fn width() -> usize {
    if let Some(columns) = env::var("COLUMNS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        && columns > 0
    {
        return columns;
    }
    let mut size = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: size points to a writable winsize for this request.
    if unsafe { libc::ioctl(io::stdout().as_raw_fd(), libc::TIOCGWINSZ, &mut size) } == 0
        && size.ws_col > 0
    {
        return usize::from(size.ws_col);
    }
    80
}

pub fn table<const N: usize>(headers: [&str; N], rows: &[[String; N]]) {
    print!("{}", render_table(headers, rows, width(), color()));
}

fn render_table<const N: usize>(
    headers: [&str; N],
    rows: &[[String; N]],
    width: usize,
    color: bool,
) -> String {
    use std::fmt::Write as _;
    let mut output = String::new();
    let mut widths = headers.map(|value| value.chars().count());
    for row in rows {
        for (index, cell) in row.iter().enumerate() {
            widths[index] = widths[index].max(cell.chars().count());
        }
    }
    if widths.iter().sum::<usize>() + N * 2 > width {
        for row in rows {
            for (index, cell) in row.iter().enumerate() {
                let header = styled(headers[index], "1", color);
                let _ = writeln!(output, "  {header}  {cell}");
            }
            output.push('\n');
        }
    } else {
        let header = headers
            .iter()
            .enumerate()
            .map(|(index, text)| format!("{text:width$}", width = widths[index]))
            .collect::<Vec<_>>()
            .join("  ");
        let _ = writeln!(output, "  {}", styled(header.trim_end(), "1", color));
        for row in rows {
            let line = row
                .iter()
                .enumerate()
                .map(|(index, text)| format!("{text:width$}", width = widths[index]))
                .collect::<Vec<_>>()
                .join("  ");
            let _ = writeln!(output, "  {}", line.trim_end());
        }
    }
    output
}

pub fn short_key(value: &str) -> String {
    if value.is_ascii() && value.len() > 16 {
        return format!("{}…{}", &value[..8], &value[value.len() - 8..]);
    }
    escaped(value)
}

fn joined(items: impl Iterator<Item = String>) -> String {
    let result = items.collect::<Vec<_>>().join(", ");
    if result.is_empty() {
        "—".into()
    } else {
        result
    }
}

pub fn readers(config: &Config, repo: &Repo) -> String {
    joined(repo.read.iter().map(|key| {
        let mut labels = config
            .peers
            .iter()
            .filter(|(_, peer_key)| *peer_key == key)
            .map(|(label, _)| escaped(label))
            .peekable();
        if labels.peek().is_none() {
            short_key(key)
        } else {
            labels.collect::<Vec<_>>().join(" / ")
        }
    }))
}

pub enum RepoState {
    Available,
    Unpinned,
    Unavailable,
}

pub fn repo_state(repo: &Repo) -> RepoState {
    if !repo.is_pinned() {
        RepoState::Unpinned
    } else if repo.verified_git_dir().is_ok() {
        RepoState::Available
    } else {
        RepoState::Unavailable
    }
}

pub fn repo_list(config: &Config, key: &str) {
    if config.repos.is_empty() {
        println!("No repositories are registered. Register a checkout to share it.");
        command(&repo_add_command());
        return;
    }
    let rows = config
        .repos
        .iter()
        .map(|(name, repo)| {
            [
                escaped(name),
                display_path(&repo.path),
                readers(config, repo),
                match repo_state(repo) {
                    RepoState::Available => "available",
                    RepoState::Unpinned => "unpinned",
                    RepoState::Unavailable => "unavailable",
                }
                .into(),
            ]
        })
        .collect::<Vec<_>>();
    table(["REPOSITORY", "LOCATION", "READERS", "STATE"], &rows);
    println!("\n{}", heading("Share links"));
    for name in config.repos.keys() {
        println!(
            "  {}",
            crate::share_link(key, Some(name), config.identity.name.as_deref())
        );
    }
}

pub fn peer_list(config: &Config) {
    let keys: BTreeSet<_> = config
        .repos
        .values()
        .flat_map(|repo| repo.read.iter())
        .collect();
    let mut rows = config
        .peers
        .iter()
        .map(|(name, key)| [escaped(name), short_key(key), read_access(config, key)])
        .collect::<Vec<_>>();
    for key in keys {
        if !config.peers.values().any(|value| value == key) {
            rows.push(["—".into(), short_key(key), read_access(config, key)]);
        }
    }
    if rows.is_empty() {
        println!("No peers are saved. Ask your teammate to run git peer id, then save their link.");
        command("git peer add '<link>'");
        return;
    }
    table(["PEER", "PUBLIC KEY", "CAN READ"], &rows);
    println!("\n{} saved peers", config.peers.len());
}

pub fn permission_destination(permission: Permission, prefix: Option<&str>) -> String {
    match permission {
        Permission::Read => "fetch only".into(),
        Permission::Push => prefix.map_or_else(
            || "reserved inbox".into(),
            |prefix| format!("refs/remotes/{prefix}/*"),
        ),
        Permission::Write => "bare repository".into(),
    }
}

fn read_access(config: &Config, key: &str) -> String {
    joined(config.repos.iter().filter_map(|(name, repo)| {
        let permission = repo.permission(key)?;
        let name = escaped(name);
        Some(match permission {
            Permission::Read => format!("{name} (read)"),
            Permission::Push | Permission::Write => {
                let destination = permission_destination(permission, repo.inbox_prefix(key));
                format!("{name} ({} → {destination})", permission.label())
            }
        })
    }))
}

pub fn shared_repos(peer: &str, key: &str, repos: &[String], in_checkout: bool) {
    let peer = escaped(peer);
    if repos.is_empty() {
        println!("{peer} shares no repositories with you.");
        return;
    }
    println!(
        "{peer} shares {} {} with you.\n",
        repos.len(),
        if repos.len() == 1 {
            "repository"
        } else {
            "repositories"
        }
    );
    for repo in repos {
        println!("  {}", escaped(repo));
    }
    let first = &repos[0];
    println!();
    if in_checkout {
        println!("Add a repository to this checkout.");
        command(&format!(
            "git peer add {}",
            shell_quote(&format!("{peer}/{first}"))
        ));
    } else {
        println!("Clone a repository into a new checkout.");
        command(&format!(
            "git clone {}",
            shell_quote(&crate::share_link(key, Some(first), Some(&peer)))
        ));
    }
}

pub fn welcome(in_checkout: bool) {
    println!(
        "{}",
        heading("git peer · Share Git repositories directly with teammates")
    );
    println!("\n{}", heading("Share a checkout"));
    if in_checkout {
        command(&repo_add_command());
    } else {
        command("git peer repo add <path>");
    }
    command("git peer admit <peer> <repo>");
    command("git peer serve");
    println!("\n{}", heading("Read a teammate’s repository"));
    command("git peer id");
    command("git peer add '<link>'");
    command("git peer repos <peer>");
    println!("\nRun git peer --help for all commands.");
}

pub fn status_heading(label: &str, ready: bool) {
    let mark = if ready { "●" } else { "○" };
    let tint = if ready { "32" } else { "2" };
    println!(
        "{} {}  v{}",
        styled(mark, tint, color()),
        heading(label),
        env!("CARGO_PKG_VERSION")
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_stack_on_narrow_terminals_and_respect_color() {
        let rows = [["fixture".into(), "available".into()]];
        assert!(render_table(["REPOSITORY", "STATE"], &rows, 80, true).contains("\x1b[1m"));
        let narrow = render_table(["REPOSITORY", "STATE"], &rows, 16, false);
        assert!(narrow.contains("REPOSITORY  fixture\n  STATE  available"));
        assert!(!narrow.contains('\x1b'));
    }

    #[test]
    fn display_escapes_control_characters_and_quotes_arguments() {
        assert_eq!(escaped("a\n\x1b[31m"), "a\\n\\u{1b}[31m");
        assert_eq!(shell_quote("single'quote"), "'single'\\''quote'");
    }
}
