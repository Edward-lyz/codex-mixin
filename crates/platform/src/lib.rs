//! Operating-system adapters used by the cross-platform core.
//!
//! Callers express intent through this module instead of branching on an OS.
//! Platform-specific process flags, paths, and permission tools stay here.

mod agent_apps;
pub mod agy_interactive;
pub mod claude_interactive;
mod codex_cli;
mod desktop;
mod files;
pub mod oauth;
mod package;
mod paths;

// Pi Roam's Mac app and Windows CLI always use the home-relative config root.
pub const PI_ROAM_CONFIG_ENV: &str = if cfg!(any(target_os = "macos", windows)) {
    ""
} else {
    "XDG_CONFIG_HOME"
};
mod permissions;
mod process;
pub mod proxy;
mod shell;
mod signing;
mod startup_service;
mod terminal;

pub use codex_cli::{
    codex_cli_candidates, launcher_command, path_executable_candidates, tokio_launcher_command,
};
pub use desktop::{
    DesktopNotification, NotificationDelivery, RunningDesktopApp, codex_desktop_apps,
    desktop_app_restart_hint, desktop_environment_hint, restart_desktop_app, running_desktop_app,
    show_notification,
};
pub use files::{
    EXECUTABLE_SUFFIX, OwnerOnlyStatus, ensure_owner_only_dir, executable_file_name,
    is_portable_archive_component, lock_exclusive, make_executable, make_private_executable,
    make_private_executable_on, owner_only_status, persist_temp_path, replace_symlink,
    set_owner_only_dir_mode, set_owner_only_mode, set_owner_only_mode_on, sync_published_file,
    write_atomic_if_changed, write_owner_only,
};
pub use package::{PackageTarget, package_target};
pub use paths::{
    claude_desktop_config_root, default_mixin_home, dsh_home, grok_home, home_dir,
    home_dir_required, load_mixin_location, mixin_config_path, mixin_location_file, os_name,
    set_home_env, set_tokio_home_env,
};
pub use permissions::{restrict_owner_only_dir, restrict_owner_only_file};
pub use process::{
    ShutdownSignal, apply_safe_plugin_env, current_executable_image_name, force_kill_process_tree,
    force_kill_process_tree_async, interactive_output_to_stderr, is_forbidden_agent_launch_env,
    isolate_process_group, isolate_tokio_process_group, kill_process_tree, kill_process_tree_async,
    pid_is_running, prepare_background_command, prepare_background_tokio_command,
    prepare_daemon_command, send_process_signal, supports_listener_retirement_before_process_exit,
    terminate_isolated_child, terminate_isolated_tokio_child,
};
pub use shell::{
    PYTHON_LAUNCHER, is_report_hook_command, portable_path_text, report_hook_command, shell_quote,
};
pub use signing::prepare_modified_executable;
pub use startup_service::{
    StartupServiceSpec, StartupServiceStatus, install_startup_service, lock_startup_service,
    remove_startup_service, run_startup_service_operation_if_requested, start_startup_service,
    startup_service_matches_gateway, startup_service_status, startup_service_supported,
    stop_startup_service,
};
pub use terminal::{TerminalCommand, open_terminal_window};

pub mod update;

pub mod agent_cli;
pub mod agent_credentials;
pub mod agent_startup;

pub mod installation;

pub use paths::{
    copilot_config_root, crommacode_account_key_path, crommacode_provider_path, crush_config_paths,
    framework_app_root, reasonix_home, vscodium_extensions_root,
};
#[cfg(windows)]
pub use process::system_powershell;
