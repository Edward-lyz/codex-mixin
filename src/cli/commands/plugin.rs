use clap::Subcommand;

#[derive(Debug, Subcommand)]
pub(in crate::cli) enum PluginCommand {
    #[command(flatten)]
    Native(crate::cli::commands::native_plugin::NativePluginCommand),
    /// Deprecated: `plugin native <COMMAND>` is now `plugin <COMMAND>`.
    #[command(name = "native", hide = true)]
    NativeAlias {
        #[command(subcommand)]
        command: crate::cli::commands::native_plugin::NativePluginCommand,
    },
}

pub(in crate::cli) async fn run(command: PluginCommand) -> anyhow::Result<()> {
    match command {
        PluginCommand::Native(command) | PluginCommand::NativeAlias { command } => {
            crate::cli::commands::native_plugin::run(command).await
        }
    }
}
