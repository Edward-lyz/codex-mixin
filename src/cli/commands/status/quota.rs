pub(crate) async fn quota(json_output: bool, provider_filter: Option<&str>) -> anyhow::Result<()> {
    let results = codex_mixin::application::provider::quota::rows(provider_filter).await?;
    if json_output {
        println!("{}", serde_json::to_string_pretty(&results)?);
        return Ok(());
    }
    print_quota(&results);
    Ok(())
}

pub(in crate::cli) fn print_quota(results: &[serde_json::Value]) {
    for result in results {
        let provider_label = result["display_name"]
            .as_str()
            .unwrap_or_else(|| result["provider_id"].as_str().unwrap_or("<unknown>"));
        if let Some(error) = result["error"].as_str() {
            println!("{provider_label}: error: {error}");
        } else {
            let used = &result["used"];
            let limit = &result["limit"];
            let remaining = &result["remaining"];
            let currency = result["currency"].as_str().unwrap_or("");
            if result["unit"] == "percent" && used.is_number() && remaining.is_number() {
                let reset = result["reset_at"]
                    .as_str()
                    .filter(|timestamp| chrono::DateTime::parse_from_rfc3339(timestamp).is_ok())
                    .map(|timestamp| format!(", resets {timestamp}"))
                    .unwrap_or_default();
                println!("{provider_label}: used {used}%, remaining {remaining}%{reset}");
            } else if !used.is_null() && !limit.is_null() {
                println!(
                    "{provider_label}: used {used} / {limit} {currency}, remaining {remaining}"
                );
            } else if !used.is_null() && !remaining.is_null() {
                println!(
                    "{provider_label}: used {used} {currency}, remaining {remaining} {currency}"
                );
            } else if !used.is_null() {
                println!("{provider_label}: used {used} {currency}");
            } else {
                println!("{provider_label}: remaining {remaining} {currency}");
            }
        }
    }
}
