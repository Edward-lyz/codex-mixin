#![forbid(unsafe_code)]

mod cli;
#[path = "../panel/mod.rs"]
mod panel;

pub(crate) use cli::commands::service::listener;

fn main() -> anyhow::Result<()> {
    if let Some(code) = codex_mixin::handle_claude_code_browser_intercept() {
        std::process::exit(code);
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run());
    Ok(())
}

async fn run() {
    cli::entrypoint(|start, installed_cli_path| {
        let (start_page, bind) = match start {
            cli::InteractiveStart::Dashboard { bind } => (panel::StartPage::Dashboard, bind),
            cli::InteractiveStart::Setup => (panel::StartPage::Setup, None),
        };
        Box::pin(panel::run(start_page, bind, installed_cli_path))
    })
    .await;
}
