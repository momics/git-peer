use std::path::PathBuf;

use clap::{Parser, Subcommand};

macro_rules! root_help {
    ($web:literal) => {
        concat!(
            "\
{about-with-newline}
{usage-heading} {usage}

Identity
  id          Print this machine's identity link

Peers
  add         Save a contact or attach a Git remote
  repos       Discover repositories shared with you
  list        Show saved contacts and local read grants
  activity    Show recent connections and push receipts
  admit       Grant a peer read, submission or direct write access
  revoke      Revoke a peer's repository access
  push-mode   Confirm how a remote receives pushes

Repositories
  repo        Add, list, pin or remove a registered repository
  share       Show the current checkout's sharing details

Service
  serve       Serve repositories in the foreground
  start       Start serving in the background
  stop        Stop the background service
  status      Show readiness and sharing state
  install     Start serving and enable login startup
  uninstall   Unregister the service and preserve data and executables

Configuration
  config      Locate or edit the configuration file
  doctor      Check local setup or a saved peer's connectivity
  completions Generate shell completions
  upgrade     Check for or install the latest release
",
            $web,
            "\n{options}
Examples
  Reader: git peer id
  Host:   git peer repo add . --as app
          git peer admit '<reader-identity-link>' app --as alice
          git peer serve
  Reader: git clone '<host-repository-link>'

Run git peer <command> --help for arguments and examples.
"
        )
    };
}

#[cfg(not(feature = "web-ui"))]
const ROOT_HELP: &str = root_help!("");
#[cfg(feature = "web-ui")]
const ROOT_HELP: &str = root_help!("  ui          Open the local browser interface\n");

const ADD_EXAMPLES: &str = "\
Examples
  git peer add 'git+iroh://<key>' --as alice      Save a contact
  git peer add 'git+iroh://<key>/app' --as alice  Attach in an existing checkout
  git peer add alice/app                        Use a saved contact

Adding a peer never grants access to your repositories.
Use --yes only after verifying a new key through a trusted channel.";

const ADMIT_EXAMPLE: &str = "\
On the host, grant the reader access to the whole registered repository:

  git peer admit '<reader-identity-link>' app --as alice
  git peer admit --event <event-id> app --as alice --push

Use --yes only after verifying a new key or confirming the destination change.";

#[derive(Parser)]
#[command(
    name = "git peer",
    bin_name = "git peer",
    version,
    about = "Share Git repositories directly with teammates.",
    styles = crate::ui::help_styles(),
    help_template = ROOT_HELP,
)]
pub struct Cli {
    /// Accept a new peer after verifying its displayed key out of band
    #[arg(long, global = true, hide = true)]
    pub yes: bool,
    /// Use script-friendly output
    #[arg(long, global = true)]
    pub plain: bool,
    /// Suppress confirmations and hints on successful commands
    #[arg(long, global = true)]
    pub quiet: bool,
    /// Include technical details in errors
    #[arg(long, global = true)]
    pub verbose: bool,
    /// Write structured output for status, listings and activity
    #[arg(long, global = true, conflicts_with = "plain")]
    pub json: bool,
    #[command(subcommand)]
    pub command: Action,
}

#[derive(Subcommand)]
pub enum Action {
    /// Print this machine's identity link
    Id {
        /// Also copy the complete link to the clipboard
        #[arg(long)]
        copy: bool,
    },
    /// Save a peer or attach a peer repository as a Git remote
    #[command(after_help = ADD_EXAMPLES)]
    Add {
        /// An identity link, repository link or saved peer/repository
        peer_or_repository: Option<String>,
        /// Set the local peer label
        #[arg(long = "as", value_name = "LABEL")]
        label: Option<String>,
    },
    /// List shared repositories that a saved peer grants this identity
    Repos {
        /// A saved peer label
        peer: String,
    },
    /// List saved peers and local read grants
    List,
    /// Show recent connections and confirmed push receipts
    #[command(args_conflicts_with_subcommands = true)]
    Activity(crate::activity_view::Options),
    /// Grant a peer access to a local repository
    #[command(after_help = ADMIT_EXAMPLE)]
    Admit {
        /// A saved peer label, identity link, or repository when using --event
        peer_or_repository: Option<String>,
        /// A registered repository on this machine
        repository: Option<String>,
        /// Use the authenticated key from a recent connection denial
        #[arg(long, conflicts_with = "yes")]
        event: Option<String>,
        /// Set the local peer label
        #[arg(long = "as", value_name = "LABEL")]
        label: Option<String>,
        /// Allow fetches only
        #[arg(long, group = "permission")]
        read: bool,
        /// Allow branch submissions to the peer's reserved inbox
        #[arg(long, group = "permission")]
        push: bool,
        /// Allow direct branch updates to a bare repository
        #[arg(long, group = "permission")]
        write: bool,
    },
    /// Remove a peer's access to a local repository
    Revoke {
        /// A saved peer label or the reader's identity link
        peer: String,
        /// A registered repository on this machine
        repository: String,
        /// Remove submission or direct write permission and retain read access
        #[arg(long)]
        push: bool,
    },
    /// Confirm how a saved Git remote receives pushes
    #[command(
        after_help = "The first push remembers the destination granted by the host. Confirm a change with the host and use this command to record it. Use --yes to record an independently verified choice."
    )]
    PushMode {
        /// An existing Git remote in this checkout
        remote: String,
        /// Expect submissions to a reserved inbox
        #[arg(long, required_unless_present = "write", conflicts_with = "write")]
        push: bool,
        /// Expect direct branch updates
        #[arg(long, required_unless_present = "push")]
        write: bool,
    },
    /// Manage local repositories
    Repo {
        #[command(subcommand)]
        command: RepoAction,
    },
    /// Show the sharing details for the current registered checkout
    Share {
        /// Copy the repository link to the clipboard
        #[arg(long)]
        copy: bool,
    },
    /// Locate or edit the configuration file
    Config {
        #[command(subcommand)]
        command: ConfigAction,
    },
    /// Serve shared repositories in the foreground
    Serve,
    /// Start serving shared repositories in the background
    Start,
    /// Stop the background service
    Stop,
    /// Show service state and readiness
    Status,
    /// Register the per-user service, enable login startup and start it
    Install,
    /// Stop and unregister the per-user service, preserving data and executables
    Uninstall,
    /// Check local setup or explicitly contact a saved peer
    Doctor {
        /// Check a saved peer's connectivity and accessible repositories
        peer: Option<String>,
    },
    /// Print completions for the selected shell
    Completions {
        /// The shell to generate completions for
        #[arg(value_enum)]
        shell: crate::completions::Shell,
    },
    /// Open the local browser interface
    #[cfg(feature = "web-ui")]
    Ui {
        /// Print a one-time session URL without opening the browser
        #[arg(long)]
        no_open: bool,
    },
    /// Check for or install the latest release
    Upgrade {
        /// Report whether a newer release exists
        #[arg(long)]
        check: bool,
        /// Require a GitHub build attestation for the release archive
        #[arg(long, conflicts_with = "check")]
        verify: bool,
    },
}

#[derive(Subcommand)]
pub enum RepoAction {
    /// Register a working tree or bare Git repository
    Add {
        /// Path to the repository root
        path: PathBuf,
        /// Override the repository name
        #[arg(long = "as", value_name = "NAME")]
        name: Option<String>,
    },
    /// Pin an existing registration after verifying its repository path
    Pin {
        /// The registered repository name
        name: String,
    },
    /// List repository registrations and share links
    List,
    /// Print a registered repository's complete share link
    Url {
        /// The registered repository name
        name: String,
        /// Also copy the complete link to the clipboard
        #[arg(long)]
        copy: bool,
    },
    /// Remove a repository registration and all its grants
    Remove {
        /// The registered repository name
        name: String,
    },
}

#[derive(Subcommand)]
pub enum ConfigAction {
    /// Print the resolved configuration path
    Path,
    /// Open the configuration in the configured editor
    Edit,
}
