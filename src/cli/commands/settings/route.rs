use codex_mixin::application::routing::{self, ModelRoute};
use serde_json::json;

pub(in crate::cli) fn list_routes(json_output: bool) -> anyhow::Result<()> {
    let routes = routing::list_routes()?;
    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({ "routes": routes }))?
        );
    } else if routes.is_empty() {
        println!("no model routes configured");
    } else {
        for entry in routes {
            let kind_label = match &entry.route {
                ModelRoute::Fusion(profile) => format!("fusion:{}", profile.effort.as_str()),
                other => other.kind().to_owned(),
            };
            println!(
                "{} [{}] {}",
                entry.model,
                kind_label,
                if entry.enabled { "enabled" } else { "disabled" }
            );
            if !entry.missing_models.is_empty() {
                println!(
                    "  missing provider model(s): {}; restore them upstream or edit the route, then run `codex-mixin route enable --model {}`",
                    entry.missing_models.join(", "),
                    entry.model
                );
            }
        }
    }
    Ok(())
}

pub(in crate::cli) fn get_route(model: &str, json_output: bool) -> anyhow::Result<()> {
    let route = routing::get_route(model)?;
    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({ "route": route }))?
        );
    } else if let Some(route) = route {
        println!("{}", serde_json::to_string_pretty(&route)?);
    } else {
        anyhow::bail!("model route not found: {model}");
    }
    Ok(())
}

pub(in crate::cli) fn set_route(
    route_json: &str,
    replace_model: Option<&str>,
) -> anyhow::Result<()> {
    let route: ModelRoute = serde_json::from_str(route_json)?;
    let model = routing::set_route(route, replace_model)?;
    println!("model route saved: {model}");
    Ok(())
}

pub(in crate::cli) fn delete_route(model: &str) -> anyhow::Result<()> {
    let model = routing::delete_route(model)?;
    println!("model route deleted: {model}");
    Ok(())
}
