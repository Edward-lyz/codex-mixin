use codex_mixin::application::provider::remote;
use serde_json::json;
use std::io::IsTerminal;

use crate::cli::args::RemoteCommand;

fn print_invitation(invite: &serde_json::Value, json: bool) {
    if json {
        println!("{invite}");
    } else {
        println!("{}", invite["link"].as_str().unwrap_or_default());
    }
}

fn read_link(link: Option<String>, json: bool) -> anyhow::Result<String> {
    if let Some(value) = link {
        return Ok(value);
    }
    if std::io::stdin().is_terminal() {
        anyhow::ensure!(!json, "pass the link through stdin or --link @env:NAME");
        return super::providers::setup::read_secret("Mixin pairing link: ");
    }
    use std::io::{BufRead, Read};
    let mut line = String::new();
    // Allow CRLF after the longest link and detect truncation.
    let limit = (remote::MAX_LINK_BYTES + b"\r\n".len() + 1) as u64;
    std::io::stdin().lock().take(limit).read_line(&mut line)?;
    anyhow::ensure!((line.len() as u64) < limit, "Mixin invitation is too long");
    Ok(line)
}

pub(in crate::cli) async fn run(command: RemoteCommand) -> anyhow::Result<()> {
    match command {
        RemoteCommand::Relay { bind } => codex_mixin::server::relay::serve(bind).await?,
        RemoteCommand::Share {
            via,
            name,
            pairing,
            access,
            json,
        } => {
            let options =
                remote::InvitationOptions::new(pairing.expires_in_minutes, pairing.max_devices)?;
            let invite =
                remote::share_with_options(&via, &name, access.parse_limits()?, options).await?;
            print_invitation(&invite, json);
        }
        RemoteCommand::Unshare { json } => {
            remote::unshare().await?;
            if json {
                println!("{}", json!({"sharing":false}));
            }
        }
        RemoteCommand::Invite {
            url,
            name,
            pairing,
            access,
            json,
        } => {
            let options =
                remote::InvitationOptions::new(pairing.expires_in_minutes, pairing.max_devices)?;
            let invite =
                remote::invite_with_options(&url, &name, access.parse_limits()?, options).await?;
            print_invitation(&invite, json);
        }
        RemoteCommand::Join {
            link,
            id,
            display_name,
            json,
        } => {
            let link = read_link(link, json)?;
            let (id, count) = super::providers::join_remote(&link, id, display_name).await?;
            if json {
                println!("{}", json!({"provider_id": id, "model_count": count}));
            } else {
                println!("Connected to {id} ({count} models)");
            }
        }
        RemoteCommand::Status { id, json } => {
            let info = remote::status(&id).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&info)?);
            } else {
                println!(
                    "{id}  Mixin {}",
                    info["mixin_version"].as_str().unwrap_or_default()
                );
                for p in info["providers"].as_array().into_iter().flatten() {
                    println!(
                        "  {}  {}  {}",
                        p["id"].as_str().unwrap_or_default(),
                        p["display_name"].as_str().unwrap_or_default(),
                        p["readiness"].as_str().unwrap_or_default()
                    );
                }
                for model in info["models"].as_array().into_iter().flatten() {
                    let selected = if model["selected"] == true { "*" } else { "-" };
                    let mut details = vec![
                        model["display_name"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned(),
                    ];
                    details.extend(
                        model["origin"]["route_kind"]
                            .as_str()
                            .map(|kind| format!("[{kind}]")),
                    );
                    details.extend(
                        model["context_window"]
                            .as_u64()
                            .map(|size| format!("{size} context")),
                    );
                    details.extend(
                        model["max_output_tokens"]
                            .as_u64()
                            .map(|limit| format!("{limit} max output")),
                    );
                    details.extend(
                        [
                            ("supports_image", "vision"),
                            ("supports_thinking", "reasoning"),
                            ("supports_function_tools", "tools"),
                            ("supports_web_search", "web search"),
                            ("supports_tool_search", "tool search"),
                        ]
                        .into_iter()
                        .filter(|(field, _)| model[*field] == true)
                        .map(|(_, label)| label.to_owned()),
                    );
                    let rates = &model["origin"]["price_usd_per_million"]["base"];
                    if let (Some(input), Some(output)) =
                        (rates["input"].as_f64(), rates["output"].as_f64())
                    {
                        details.push(format!("${input} in / ${output} out per 1M tokens"));
                    }
                    println!(
                        "{selected} {}  {}",
                        model["id"].as_str().unwrap_or_default(),
                        details.join("  ")
                    );
                }
                if let Some(rows) = info["quotas"].as_array() {
                    super::status::print_quota(rows);
                }
            }
        }
        RemoteCommand::Usage {
            id,
            days,
            daily,
            series,
            window,
            by_provider,
            json,
        } => {
            if series {
                super::status::usage_series(json, window.as_deref(), None, by_provider, Some(&id))
                    .await?;
            } else if daily {
                super::status::usage_daily(json, days, Some(&id), None).await?;
            } else {
                super::status::usage(json, days, Some(&id), None).await?;
            }
        }
        RemoteCommand::Devices { json } => {
            let (devices, gateway_urls) = remote::list()?;
            if json {
                println!(
                    "{}",
                    json!({"devices": devices, "gateway_urls": gateway_urls, "sharing":remote::sharing_status(&gateway_urls)?})
                );
            } else {
                for device in devices {
                    let progress = device["max_devices"]
                        .as_u64()
                        .filter(|&max| max > 1)
                        .map(|max| format!(" ({}/{max})", device["paired_devices"]))
                        .unwrap_or_default();
                    println!(
                        "{}  {}{progress}  {}",
                        device["id"].as_str().unwrap_or_default(),
                        device["status"].as_str().unwrap_or_default(),
                        device["name"].as_str().unwrap_or_default()
                    );
                }
            }
        }
        RemoteCommand::Revoke { id, json } => {
            remote::revoke(&id)?;
            if json {
                println!("{}", json!({"revoked": id}));
            } else {
                println!("Revoked Mixin device {id}");
            }
        }
    }
    Ok(())
}
