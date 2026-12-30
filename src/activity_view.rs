use std::io::{self, Write};
use std::mem::MaybeUninit;

use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};

use crate::activity::{self, ConnectionStatus, History, RecentPeer};
use crate::config::{self, Config};
use crate::push::{PushMode, Receipt};
use crate::ui;

const RECEIPT_LIMIT: usize = 20;

#[derive(Args, Default)]
pub struct Options {
    /// Show peers whose latest connection was denied for lack of access
    #[arg(long, conflicts_with = "push")]
    denied: bool,
    /// Show push receipts with confirmed ref updates
    #[arg(long)]
    push: bool,
    #[command(subcommand)]
    command: Option<ActivityAction>,
}

#[derive(Subcommand)]
enum ActivityAction {
    /// Forget recent connections; keep saved contacts and push receipts
    Clear,
    /// Show a recent connection or push receipt
    Show {
        /// Full event ID or an unambiguous prefix of at least eight characters
        event: String,
    },
}

enum Entry<'a> {
    Peer(&'a RecentPeer),
    Push(&'a Receipt),
}

impl Entry<'_> {
    fn id(&self) -> &str {
        match self {
            Self::Peer(peer) => &peer.id,
            Self::Push(receipt) => &receipt.operation,
        }
    }

    fn value(&self) -> Result<serde_json::Value> {
        Ok(match self {
            Self::Peer(peer) => serde_json::json!({
                "id": peer.id,
                "time": peer.time,
                "peer": peer.peer,
                "status": status_name(peer.status),
                "count": peer.count,
            }),
            Self::Push(receipt) => serde_json::to_value(receipt)?,
        })
    }

    fn write_json(&self, out: &mut impl Write) -> Result<()> {
        // Keep the command's original field order for push receipts.
        match self {
            Self::Peer(_) => serde_json::to_writer(&mut *out, &self.value()?)?,
            Self::Push(receipt) => serde_json::to_writer(&mut *out, receipt)?,
        }
        writeln!(out)?;
        Ok(())
    }
}

fn find_entry<'a>(history: &'a History, prefix: &str) -> Result<Entry<'a>> {
    ensure!(
        (8..=64).contains(&prefix.len()) && prefix.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "give a complete event ID or at least eight hexadecimal characters"
    );
    let prefix = prefix.to_ascii_lowercase();
    let mut matching = history
        .peers
        .iter()
        .map(Entry::Peer)
        .chain(history.receipts.iter().map(Entry::Push))
        .filter(|entry| entry.id().starts_with(&prefix));
    let entry = matching.next().context("event is missing or has expired")?;
    ensure!(
        matching.next().is_none(),
        "event ID is ambiguous; use git peer activity --json or --push --json to get the full ID"
    );
    Ok(entry)
}

#[cfg(feature = "web-ui")]
pub fn event_details(prefix: &str) -> Result<serde_json::Value> {
    find_entry(&activity::history()?, prefix)?.value()
}

#[cfg(feature = "web-ui")]
pub fn timeline() -> Result<serde_json::Value> {
    let history = activity::history()?;
    let events = history
        .peers
        .iter()
        .map(|peer| Entry::Peer(peer).value())
        .collect::<Result<Vec<_>>>()?;
    let receipts = history.receipts.into_iter().rev().collect::<Vec<_>>();
    Ok(serde_json::json!({"events": events, "receipts": receipts, "dropped": history.dropped}))
}

pub struct PeerAdmission {
    id: String,
    pub key: String,
}

impl PeerAdmission {
    pub fn recheck(&self) -> Result<()> {
        ensure!(
            activity::recent()?.peers.iter().any(|peer| {
                peer.id == self.id
                    && peer.peer == self.key
                    && peer.status == ConnectionStatus::Denied
            }),
            "the connection denial changed or expired during confirmation; check recent peers and try again"
        );
        Ok(())
    }
}

pub fn admission_event(prefix: &str) -> Result<PeerAdmission> {
    let history = activity::history()?;
    match find_entry(&history, prefix)? {
        Entry::Peer(peer) if peer.status == ConnectionStatus::Denied => Ok(PeerAdmission {
            id: peer.id.clone(),
            key: config::canonical_key(&peer.peer)?,
        }),
        _ => anyhow::bail!(
            "only authenticated connection denials caused by a missing grant can be used to admit a peer"
        ),
    }
}

fn status_name(status: ConnectionStatus) -> &'static str {
    match status {
        ConnectionStatus::Admitted => "admitted",
        ConnectionStatus::Denied => "denied",
        ConnectionStatus::Unavailable => "unavailable",
    }
}

fn destination(mode: &PushMode) -> &'static str {
    match mode {
        PushMode::Inbox { .. } => "inbox",
        PushMode::Direct => "direct",
    }
}

fn age(time: u64, now: u64) -> String {
    let seconds = now.saturating_sub(time);
    for (size, unit) in [(86_400, "d"), (3_600, "h"), (60, "m")] {
        if seconds >= size {
            return format!("{}{unit} ago", seconds / size);
        }
    }
    format!("{seconds}s ago")
}

fn exact_time(timestamp: u64) -> String {
    let Ok(timestamp) = libc::time_t::try_from(timestamp) else {
        return format!("{timestamp} (Unix seconds)");
    };
    let mut buffer = MaybeUninit::<libc::tm>::uninit();
    // SAFETY: timestamp is valid and buffer can hold a struct tm.
    let time = unsafe { libc::gmtime_r(&timestamp, buffer.as_mut_ptr()) };
    if time.is_null() {
        return format!("{timestamp} (Unix seconds)");
    }
    // SAFETY: a non-null result means gmtime_r initialized buffer.
    let time = unsafe { buffer.assume_init() };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
        i64::from(time.tm_year) + 1900,
        time.tm_mon + 1,
        time.tm_mday,
        time.tm_hour,
        time.tm_min,
        time.tm_sec
    )
}

fn display_id(id: &str, pretty: bool) -> String {
    ui::escaped(if pretty {
        id.get(..8).unwrap_or(id)
    } else {
        id
    })
}

fn peer_name(config: &Config, key: &str) -> String {
    let names = config
        .peers
        .iter()
        .filter(|(_, value)| *value == key)
        .map(|(name, _)| ui::escaped(name))
        .collect::<Vec<_>>();
    if names.is_empty() {
        ui::short_key(key)
    } else {
        names.join(", ")
    }
}

fn update_count(receipt: &Receipt) -> usize {
    receipt
        .updates
        .len()
        .saturating_add(receipt.omitted_updates)
}

fn show_peer(peer: &RecentPeer, config: &Config) {
    println!("Last seen   {}", exact_time(peer.time));
    println!("Peer        {}", peer_name(config, &peer.peer));
    println!("Key         {}", ui::escaped(&peer.peer));
    println!("Status      {}", status_name(peer.status));
    println!("Attempts    {}", peer.count);
    println!("Event       {}", ui::escaped(&peer.id));
    if peer.status == ConnectionStatus::Denied {
        println!("This device had no current grant.");
    }
}

fn show_receipt(receipt: &Receipt, config: &Config) {
    println!("Pushed    {}", exact_time(receipt.time));
    println!("Peer      {}", peer_name(config, &receipt.peer));
    println!("Key       {}", ui::escaped(&receipt.peer));
    println!("Project   {}", ui::escaped(&receipt.repository));
    println!("Target    {}", destination(&receipt.mode));
    println!("Updated   {}", update_count(receipt));
    println!("Event     {}", ui::escaped(&receipt.operation));
    for update in &receipt.updates {
        println!("Ref       {}", ui::escaped(&update.reference));
        println!(
            "Update    {} → {}",
            ui::escaped(&update.old),
            ui::escaped(&update.new)
        );
    }
    if receipt.omitted_updates > 0 {
        println!(
            "The receipt reached its size limit before recording details for {} additional ref updates.",
            receipt.omitted_updates
        );
    }
    let repo = config.repos.get(&receipt.repository).filter(|repo| {
        repo.registration_id() == Some(receipt.registration.as_str())
            && repo.verified_git_dir().is_ok()
    });
    let Some(repo) = repo else {
        println!("\nThe original registration is unavailable.");
        return;
    };
    let checkout = crate::checkout_root(None)
        .or_else(|| std::env::current_dir().ok())
        .and_then(|root| root.canonicalize().ok());
    if checkout.as_ref() != Some(&repo.path) {
        println!(
            "\nOpen the registered checkout to review this update.\n  {}",
            ui::display_path(&repo.path)
        );
        return;
    }
    let oids = receipt
        .updates
        .iter()
        .map(|update| {
            if update.new.bytes().all(|byte| byte == b'0') {
                &update.old
            } else {
                &update.new
            }
        })
        .filter(|oid| {
            matches!(oid.len(), 40 | 64) && oid.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
        .collect::<Vec<_>>();
    if !oids.is_empty() {
        println!("\nReview the recorded commit in this checkout.");
        for oid in oids {
            ui::command(&format!("git show --end-of-options {oid}"));
        }
    }
}

fn print_rows<const N: usize>(
    headers: [&str; N],
    rows: &[[String; N]],
    empty: &str,
    pretty: bool,
) -> Result<()> {
    if pretty {
        if rows.is_empty() {
            println!("{empty}");
        } else {
            ui::table(headers, rows);
        }
    } else {
        let mut out = io::stdout().lock();
        for row in rows {
            writeln!(out, "{}", row.join("\t"))?;
        }
    }
    Ok(())
}

pub fn run(options: Options, display: ui::Output, json: bool) -> Result<()> {
    if matches!(options.command, Some(ActivityAction::Clear)) {
        activity::clear()?;
        if !display.quiet() && !json {
            println!("Cleared recent connections. Saved contacts and push receipts remain.");
        }
        return Ok(());
    }

    let pretty = display.pretty();
    let config = if json {
        Config::default()
    } else {
        config::load().unwrap_or_default()
    };
    if let Some(ActivityAction::Show { event }) = options.command {
        let history = activity::history()?;
        print_dropped(history.dropped, display);
        let entry = find_entry(&history, &event)?;
        if json {
            return entry.write_json(&mut io::stdout().lock());
        }
        match entry {
            Entry::Peer(peer) => show_peer(peer, &config),
            Entry::Push(receipt) => show_receipt(receipt, &config),
        }
        return Ok(());
    }

    let now = activity::now();
    if options.push {
        let history = activity::history()?;
        print_dropped(history.dropped, display);
        let receipts = history.receipts.iter().rev();
        if json {
            let mut out = io::stdout().lock();
            for receipt in receipts {
                Entry::Push(receipt).write_json(&mut out)?;
            }
        } else {
            let rows = receipts
                .take(RECEIPT_LIMIT)
                .map(|receipt| {
                    [
                        age(receipt.time, now),
                        peer_name(&config, &receipt.peer),
                        ui::escaped(&receipt.repository),
                        destination(&receipt.mode).into(),
                        update_count(receipt).to_string(),
                        display_id(&receipt.operation, pretty),
                    ]
                })
                .collect::<Vec<_>>();
            print_rows(
                ["WHEN", "PEER", "PROJECT", "TARGET", "UPDATED", "EVENT"],
                &rows,
                "No recent push receipts.",
                pretty,
            )?;
        }
    } else {
        let recent = activity::recent()?;
        print_dropped(recent.dropped, display);
        let peers = recent
            .peers
            .iter()
            .filter(|peer| !options.denied || peer.status == ConnectionStatus::Denied);
        if json {
            let mut out = io::stdout().lock();
            for peer in peers {
                Entry::Peer(peer).write_json(&mut out)?;
            }
        } else {
            let rows = peers
                .map(|peer| {
                    [
                        age(peer.time, now),
                        peer_name(&config, &peer.peer),
                        status_name(peer.status).into(),
                        peer.count.to_string(),
                        display_id(&peer.id, pretty),
                    ]
                })
                .collect::<Vec<_>>();
            let empty = if options.denied {
                "No recent denied connections."
            } else {
                "No recent connections."
            };
            print_rows(
                ["LAST SEEN", "PEER", "STATUS", "ATTEMPTS", "EVENT"],
                &rows,
                empty,
                pretty,
            )?;
        }
    }
    Ok(())
}

fn print_dropped(count: u64, display: ui::Output) {
    if count > 0 && !display.quiet() {
        eprintln!("{count} activity records were dropped.");
    }
}

pub fn print_status_summary() {
    let Ok(history) = activity::recent() else {
        return;
    };
    if !history.peers.is_empty() {
        let denied = history
            .peers
            .iter()
            .filter(|peer| peer.status == ConnectionStatus::Denied)
            .count();
        println!("\nRecent peers   {} · {denied} denied", history.peers.len());
        ui::command("git peer activity");
    }
}
