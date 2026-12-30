//! Keep a dispatched native manager action serialized even if its waiting CLI
//! exits. The action helper owns a short-lived operation lock; it may mutate
//! the job only after its transaction-owning parent grants permission.
use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::process::{Command, Output, Stdio};

use anyhow::Context;

use super::{definition, implementation, startup_lock_directory};

const HELPER_ARG: &str = "--internal-startup-operation";
const READY: u8 = b'R';
const GO: u8 = b'G';

pub(super) fn lock_file(operation: bool) -> anyhow::Result<File> {
    let id = definition::service_id()?.map(|id| {
        if cfg!(windows) {
            id.to_ascii_lowercase()
        } else {
            id
        }
    });
    let name = id.map_or_else(|| "default".to_owned(), |id| format!("service-{id}"));
    let suffix = if operation {
        ".operation.lock"
    } else {
        ".lock"
    };
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(startup_lock_directory()?.join(format!("{name}{suffix}")))?;
    crate::lock_exclusive(&lock)?;
    Ok(lock)
}

/// The caller already holds the transaction lock. A separate helper locks the
/// operation before asking permission; if the parent disappears before
/// granting it, EOF prevents any delayed mutation.
pub(super) fn run_command(command: Command) -> anyhow::Result<Output> {
    let mut helper = Command::new(std::env::current_exe()?);
    helper
        .arg(HELPER_ARG)
        .arg(command.get_program())
        .args(command.get_args())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = command.get_current_dir() {
        helper.current_dir(dir);
    }
    for (key, value) in command.get_envs() {
        if let Some(value) = value {
            helper.env(key, value);
        } else {
            helper.env_remove(key);
        }
    }
    crate::prepare_daemon_command(&mut helper)?;
    let mut child = helper
        .spawn()
        .context("launch native startup operation helper")?;
    let mut ready = [0u8];
    let read = child
        .stdout
        .as_mut()
        .context("missing operation helper output")?
        .read_exact(&mut ready);
    if read.is_err() || ready[0] != READY {
        drop(child.stdin.take()); // no permission was sent
        let result = child.wait_with_output()?;
        anyhow::bail!(
            "native startup operation helper did not become ready: {}",
            String::from_utf8_lossy(&result.stderr).trim()
        );
    }
    let authorization = child
        .stdin
        .take()
        .context("missing operation helper input")?
        .write_all(&[GO]);
    let result = child.wait_with_output()?;
    authorization.context("authorize native startup operation")?;
    Ok(result)
}

/// Called before normal CLI startup. This private entry point accepts only
/// the native manager commands emitted by this platform adapter.
pub fn run_if_requested() -> anyhow::Result<bool> {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(OsStr::new(HELPER_ARG)) {
        return Ok(false);
    }

    let program = args.next().context("missing native startup manager")?;
    let args: Vec<OsString> = args.collect();
    anyhow::ensure!(
        implementation::valid_mutation(&program, &args)?,
        "invalid native startup operation"
    );
    let _operation = lock_file(true)?;
    {
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(&[READY])?;
        stdout.flush()?;
    }
    let mut permission = [0u8];
    if std::io::stdin().read_exact(&mut permission).is_err() {
        return Ok(true);
    }
    anyhow::ensure!(permission[0] == GO, "invalid startup operation permission");

    let mut command = Command::new(program);
    command.args(args);
    crate::prepare_background_command(&mut command);
    let result = command.output().context("run native startup operation")?;
    // Even if our waiting CLI was killed, the manager action is now complete.
    // Broken result pipes must not prevent the helper from exiting.
    {
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(&result.stdout);
        let _ = stdout.flush();
    }
    let _ = std::io::stderr().write_all(&result.stderr);
    std::process::exit(result.status.code().unwrap_or(1))
}
