use std::{
    io::{self, BufRead, IsTerminal, Read},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::Context;
use clap::{Args, Subcommand, ValueEnum};
use codex_mixin::application::native_plugins::{
    AccountActionCommand, AccountCheckinCommand, AccountCommand, AuthInteraction, account_action,
    install_account_cli, manage_account, sign_in_account,
};

use super::print_json;

#[derive(Args, Debug)]
pub(in crate::cli) struct AccountArgs {
    #[arg(long, global = true)]
    id: Option<String>,
    /// Approved credential purpose. Defaults to the provider's resolved browser slot.
    #[arg(long, global = true)]
    purpose: Option<String>,
    /// Print structured JSON (also the default).
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// List the available names, selection and known expiry.
    List,
    /// Save an account credential from a UTF-8 file in a new named profile.
    Import {
        name: String,
        #[arg(long)]
        file: PathBuf,
        #[arg(long, value_enum, default_value_t = ImportFormat::Credential)]
        format: ImportFormat,
    },
    /// Start a provider's approved authorization method.
    Login {
        #[arg(long)]
        method: String,
        /// Save as a new named profile without replacing the active credential.
        #[arg(long)]
        name: Option<String>,
        /// Print the approved URL and let the user open it.
        #[arg(long)]
        no_open: bool,
    },
    /// Activate a saved account profile and retain the current one.
    Use { name: String },
    /// Delete a named account profile.
    Remove { name: String },
    /// Refresh the current account through its approved provider handler.
    Refresh,
    /// Read call records from the approved provider handler.
    Calls {
        #[arg(long, default_value_t = 0)]
        since_ms: u64,
        #[arg(long, default_value_t = 25)]
        limit: usize,
    },
    /// Inspect and configure automatic check-ins.
    Checkin {
        #[command(subcommand)]
        command: CheckinCommand,
    },
    /// List actions offered for the active account.
    Actions,
    /// Execute a currently offered account action after explicit approval.
    Action {
        action: String,
        #[arg(long)]
        confirm: bool,
        /// Confirmation ID returned by the current account action listing.
        #[arg(long)]
        confirmation: Option<String>,
    },
    /// Inspect or explicitly install the provider's companion CLI.
    VendorCli {
        #[command(subcommand)]
        command: VendorCliCommand,
    },
}

#[derive(Subcommand, Debug)]
enum VendorCliCommand {
    Status,
    Install {
        #[arg(long)]
        confirm: bool,
    },
}

#[derive(Subcommand, Debug)]
enum CheckinCommand {
    Status,
    Schedule {
        #[arg(long)]
        at: String,
        #[arg(long)]
        timezone: String,
    },
    ClearSchedule,
    Enable,
    Disable,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum ImportFormat {
    Credential,
    Provider,
}

pub(super) async fn run(args: AccountArgs) -> anyhow::Result<()> {
    let id = args.id.context("plugin account requires --id")?;
    let purpose = args.purpose.as_deref();
    let command = match args.command {
        Command::List => AccountCommand::List,
        Command::Import { name, file, format } => AccountCommand::Import {
            name,
            file,
            provider_format: matches!(format, ImportFormat::Provider),
        },
        Command::Login {
            method,
            name,
            no_open,
        } => {
            return print_json(
                &sign_in_account(
                    &id,
                    args.purpose.as_deref(),
                    &method,
                    name.as_deref(),
                    |question| interact(question, no_open),
                )
                .await?,
            );
        }
        Command::Use { name } => AccountCommand::Use { name },
        Command::Remove { name } => AccountCommand::Remove { name },
        Command::Refresh => AccountCommand::Refresh,
        Command::Calls { since_ms, limit } => AccountCommand::Calls { since_ms, limit },
        Command::Checkin { command } => AccountCommand::Checkin(match command {
            CheckinCommand::Status => AccountCheckinCommand::Status,
            CheckinCommand::Schedule { at, timezone } => {
                AccountCheckinCommand::Schedule { at, timezone }
            }
            CheckinCommand::ClearSchedule => AccountCheckinCommand::ClearSchedule,
            CheckinCommand::Enable => AccountCheckinCommand::Switch { enabled: true },
            CheckinCommand::Disable => AccountCheckinCommand::Switch { enabled: false },
        }),
        Command::Actions => {
            return print_json(&account_action(&id, purpose, AccountActionCommand::List).await?);
        }
        Command::Action {
            action,
            confirm,
            confirmation,
        } => {
            return print_json(
                &account_action(
                    &id,
                    purpose,
                    AccountActionCommand::Run {
                        action,
                        confirmed: confirm,
                        confirmation,
                    },
                )
                .await?,
            );
        }
        Command::VendorCli { command } => {
            let command = match command {
                VendorCliCommand::Status => AccountActionCommand::CliStatus,
                VendorCliCommand::Install { confirm } => {
                    return print_json(&install_account_cli(&id, confirm, print_download).await?);
                }
            };
            return print_json(&account_action(&id, purpose, command).await?);
        }
    };
    print_json(&manage_account(&id, args.purpose.as_deref(), command).await?)
}

fn print_download(done: u64, total: Option<u64>) {
    if let Some(total) = total {
        eprintln!("Downloaded {done} of {total} bytes");
    } else {
        eprintln!("Downloaded {done} bytes");
    }
}

async fn interact(question: AuthInteraction, no_open: bool) -> anyhow::Result<String> {
    match question {
        AuthInteraction::Authorize { url, user_code } => {
            if let Some(code) = user_code {
                eprintln!("Enter the device code {code} on the authorization page.");
            }
            if no_open {
                eprintln!("Open {url}");
            } else {
                tokio::task::spawn_blocking(move || {
                    codex_mixin::platform::oauth::open_oauth_url(&url)
                })
                .await?
                .map_err(|_| anyhow::anyhow!("cannot open authorized login URL"))?;
            }
            Ok(String::new())
        }
        AuthInteraction::Text {
            message,
            secret,
            options,
        } => {
            eprintln!("{message}");
            for (index, option) in options.iter().enumerate() {
                eprintln!("  {}. {}", index + 1, option.label);
            }
            let mut value = read_answer(secret).await?;
            value.truncate(value.trim_end_matches(['\r', '\n']).len());
            if options.is_empty() {
                Ok(value)
            } else {
                let index = value
                    .trim()
                    .parse::<usize>()
                    .ok()
                    .and_then(|index| index.checked_sub(1));
                index
                    .and_then(|index| options.get(index))
                    .map(|option| option.value.clone())
                    .context("choose one of the displayed options")
            }
        }
    }
}

struct CancelInput(Arc<AtomicBool>);

impl Drop for CancelInput {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

async fn read_answer(secret: bool) -> anyhow::Result<String> {
    if io::stdin().is_terminal() {
        let stopped = Arc::new(AtomicBool::new(false));
        let _cancel = CancelInput(stopped.clone());
        return tokio::task::spawn_blocking(move || {
            let result =
                crate::cli::commands::providers::setup::read_terminal_line(!secret, || {
                    stopped.load(Ordering::Acquire)
                });
            eprintln!();
            result
        })
        .await?;
    }
    // A caller may leave a pipe open after cancelling. The OS closes the
    // pending stdin read on exit without holding the Tokio runtime alive.
    let (send, receive) = tokio::sync::oneshot::channel();
    std::thread::Builder::new().spawn(move || {
        let result = (|| {
            const MAX_ANSWER_BYTES: usize = 4096;
            let mut text = String::new();
            let count = io::stdin()
                .lock()
                .take((MAX_ANSWER_BYTES + 1) as u64)
                .read_line(&mut text)?;
            anyhow::ensure!(count > 0, "authorization input ended");
            anyhow::ensure!(
                count <= MAX_ANSWER_BYTES || text.ends_with('\n'),
                "authorization input is too long"
            );
            Ok::<_, anyhow::Error>(text)
        })();
        let _ = send.send(result);
    })?;
    receive.await?
}
