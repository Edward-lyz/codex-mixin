//! Error text follows the selected language; the JSON contract does not.

mod common;

use serde_json::Value;

fn usage_without_gateway(language: &str, json: bool) -> String {
    let root = tempfile::tempdir().unwrap();
    let mut command = common::cli(root.path());
    command.env("CODEX_MIXIN_LANG", language).arg("--no-tui");
    if json {
        command.arg("--json-errors");
    }
    let output = command.arg("usage").output().unwrap();
    assert!(!output.status.success());
    String::from_utf8(output.stderr).unwrap()
}

#[test]
fn terminal_errors_are_readable_in_the_selected_language() {
    let chinese = usage_without_gateway("zh-CN", false);
    assert!(
        chinese.contains("\u{7f51}\u{5173}\u{6ca1}\u{6709}\u{8fd0}\u{884c}"),
        "{chinese}"
    );
    let english = usage_without_gateway("en", false);
    assert!(english.contains("The gateway is not running"), "{english}");
    for text in [chinese, english] {
        assert!(text.contains("gateway is not running"), "{text}");
    }
}

#[test]
fn json_errors_do_not_depend_on_the_language() {
    let chinese = usage_without_gateway("zh-CN", true);
    assert_eq!(chinese, usage_without_gateway("en", true));
    let envelope: Value = serde_json::from_str(chinese.trim()).unwrap();
    assert_eq!(envelope["error"]["reason"], "gateway_not_running");
    assert_eq!(envelope["error"]["message"], "gateway is not running");
    assert_eq!(envelope["error"]["code"], "operation_failed");
}
