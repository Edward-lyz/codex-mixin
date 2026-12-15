use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, ensure};

const MANAGED_PREFIX: &str = "codex-mixin managed imagegen skill";
const MANAGED_MARKER: &str = "codex-mixin managed imagegen skill v4";
const BACKUP_SUFFIX: &str = ".codex-mixin.bak";

const MANAGED_SKILL: &str = r#"---
name: "imagegen"
description: __DESCRIPTION__
---

# Codex Mixin Image Generation

Read this file at `__SKILL_PATH__` before acting. Do not search for another imagegen Skill or inspect unrelated imagegen directories.

For image generation, always run `__PYTHON__ __SCRIPT_QUOTED__`. Do not call the built-in `image_gen` tool for generation: it bypasses Codex Mixin provider routing. Do not stop to ask for `OPENAI_API_KEY` or install Python packages.

The CLI uses only the Python standard library and sends image requests through the local Codex Mixin gateway. Image generation uses the enabled auxiliary provider's standard image endpoint when one is available. With no auxiliary provider selected, the gateway uses the official Codex image backend.

Run `__PYTHON__ scripts/image_gen.py generate --prompt <prompt> --out <path>`. The image model is fixed to `gpt-image-2` and cannot be overridden. Optional arguments include `--n`, `--size`, `--quality`, `--background`, `--output-format`, `--force`, and `--dry-run`. Put final assets in the user's requested location, or in the current project when no location is specified. Report the generated file paths.

Image editing requires the built-in `image_gen` tool because the configured upstream only supports generation. If it is unavailable, report that the managed bridge does not support editing instead of approximating the edit with a new generation.

<!-- codex-mixin managed imagegen skill v4 -->
"#;

const MANAGED_WRAPPER: &str = r#"#!/usr/bin/env python3
"""Dependency-free image generation CLI for Codex Mixin."""

from __future__ import annotations

import argparse
import base64
import json
import os
from pathlib import Path
import sys
import urllib.error
import urllib.request


def _die(message: str) -> None:
    raise SystemExit(f"Error: {message}")


def _parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="command", required=True)
    generate = subparsers.add_parser("generate", help="Generate raster images")
    prompt = generate.add_mutually_exclusive_group(required=True)
    prompt.add_argument("--prompt")
    prompt.add_argument("--prompt-file", type=Path)
    generate.add_argument("--n", type=int, default=1)
    generate.add_argument("--size", default="auto")
    generate.add_argument("--quality", default="medium")
    generate.add_argument("--background")
    generate.add_argument("--output-format", default="png", choices=("png", "jpeg", "webp"))
    generate.add_argument("--out", type=Path, default=Path("output/imagegen/output.png"))
    generate.add_argument("--force", action="store_true")
    generate.add_argument("--dry-run", action="store_true")
    args = parser.parse_args()
    if args.n < 1:
        _die("--n must be at least 1")
    return args


def _read_json_object(path: Path, label: str) -> dict:
    try:
        value = json.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError:
        _die(f"Codex Mixin {label} is missing: {path}")
    except (OSError, json.JSONDecodeError) as exc:
        _die(f"Cannot read Codex Mixin {label} {path}: {exc}")
    if not isinstance(value, dict):
        _die(f"Codex Mixin {label} must contain a JSON object: {path}")
    return value


def _gateway_config() -> tuple[str, str]:
    config_path = Path(os.getenv("CODEX_GATEWAY_CONFIG") or __MIXIN_CONFIG__).expanduser()
    runtime_path = Path(os.getenv("CODEX_GATEWAY_RUNTIME_FILE", str(config_path.with_name("runtime.json")))).expanduser()
    config = _read_json_object(config_path, "config")
    runtime = _read_json_object(runtime_path, "runtime metadata")

    bind = runtime.get("bind")
    if not isinstance(bind, str) or not bind:
        _die("Codex Mixin runtime bind must be a non-empty string")
    # The gateway may listen on all interfaces; clients on this host dial loopback.
    if bind.startswith("0.0.0.0:"):
        bind = "127.0.0.1:" + bind[len("0.0.0.0:"):]
    elif bind.startswith("[::]:"):
        bind = "[::1]:" + bind[len("[::]:"):]
    if bind.startswith("["):
        gateway_authority = bind
    elif bind.count(":") > 1:
        gateway_authority = f"[{bind}]"
    else:
        gateway_authority = bind
    return f"http://{gateway_authority}/v1/images/generations", config.get("gateway_api_key") or "codex-mixin-local"


def _output_paths(output: Path, count: int, output_format: str) -> list[Path]:
    suffix = f".{output_format}"
    output = output.with_suffix(suffix)
    if count == 1:
        return [output]
    return [output.with_name(f"{output.stem}-{index}{suffix}") for index in range(1, count + 1)]


def main() -> None:
    args = _parse_args()
    prompt = args.prompt
    if args.prompt_file is not None:
        try:
            prompt = args.prompt_file.read_text(encoding="utf-8")
        except OSError as exc:
            _die(f"Cannot read prompt file {args.prompt_file}: {exc}")
    if not prompt or not prompt.strip():
        _die("prompt must not be empty")

    endpoint, api_key = _gateway_config()
    payload = {
        "model": "gpt-image-2",
        "prompt": prompt.strip(),
        "n": args.n,
        "size": args.size,
        "quality": args.quality,
        "output_format": args.output_format,
    }
    if args.background is not None:
        payload["background"] = args.background
    outputs = _output_paths(args.out, args.n, args.output_format)
    if args.dry_run:
        print(json.dumps({"endpoint": endpoint, "payload": payload, "outputs": [str(path) for path in outputs]}, indent=2))
        return
    for output in outputs:
        if output.exists() and not args.force:
            _die(f"Output already exists: {output} (use --force to overwrite)")

    request = urllib.request.Request(
        endpoint,
        data=json.dumps(payload).encode("utf-8"),
        headers={"Authorization": f"Bearer {api_key}", "Content-Type": "application/json"},
        method="POST",
    )
    try:
        with urllib.request.urlopen(request, timeout=300) as response:
            response_body = response.read()
    except urllib.error.HTTPError as exc:
        detail = exc.read().decode("utf-8", errors="replace")
        _die(f"Image API returned HTTP {exc.code}: {detail}")
    except urllib.error.URLError as exc:
        _die(f"Cannot reach Codex Mixin image endpoint {endpoint}: {exc.reason}")

    try:
        response_json = json.loads(response_body)
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        _die(f"Image API returned invalid JSON: {exc}")
    if not isinstance(response_json, dict):
        _die("Image API returned a non-object JSON response")
    image_items = response_json.get("data")
    if not isinstance(image_items, list) or len(image_items) != len(outputs):
        _die(f"Image API returned {0 if not isinstance(image_items, list) else len(image_items)} images, expected {len(outputs)}")

    for image_item, output in zip(image_items, outputs):
        if not isinstance(image_item, dict):
            _die("Image API returned an invalid image item")
        if isinstance(image_item.get("b64_json"), str):
            try:
                image_bytes = base64.b64decode(image_item["b64_json"], validate=True)
            except ValueError as exc:
                _die(f"Image API returned invalid base64 data: {exc}")
        elif isinstance(image_item.get("url"), str):
            try:
                with urllib.request.urlopen(image_item["url"], timeout=300) as response:
                    image_bytes = response.read()
            except urllib.error.URLError as exc:
                _die(f"Cannot download generated image: {exc.reason}")
        else:
            _die("Image API response contains neither b64_json nor url")
        output.parent.mkdir(parents=True, exist_ok=True)
        output.write_bytes(image_bytes)
        print(f"Wrote {output}")


if __name__ == "__main__":
    main()

# codex-mixin managed imagegen skill v4
"#;

pub(in crate::app) fn relocated_wrapper(
    current: &[u8],
    source: &Path,
    destination: &Path,
) -> anyhow::Result<Option<Vec<u8>>> {
    // Only replace the generated config expression, not a user's Python file.
    let Ok(text) = std::str::from_utf8(current) else {
        return Ok(None);
    };
    if !text.contains(MANAGED_MARKER) {
        return Ok(None);
    }
    let previous = format!(
        "os.getenv(\"CODEX_GATEWAY_CONFIG\") or {}",
        serde_json::to_string(&source.join("config.json"))?
    );
    let replacement = format!(
        "os.getenv(\"CODEX_GATEWAY_CONFIG\") or {}",
        serde_json::to_string(&destination.join("config.json"))?
    );
    let legacy = r#"os.getenv("CODEX_GATEWAY_CONFIG", "~/.codex-mixin/config.json")"#;
    let expression = if text.contains(&previous) {
        previous.as_str()
    } else {
        legacy
    };
    ensure!(
        text.matches(expression).count() == 1,
        "managed imagegen wrapper was edited; reconnect Codex before relocating"
    );
    Ok(Some(
        text.replacen(expression, &replacement, 1).into_bytes(),
    ))
}

pub fn reconcile_imagegen_skill(
    codex_home: &Path,
    auxiliary_provider_enabled: bool,
) -> anyhow::Result<bool> {
    if auxiliary_provider_enabled {
        install_imagegen_skill(codex_home)
    } else {
        restore_imagegen_skill(codex_home)
    }
}

fn install_imagegen_skill(codex_home: &Path) -> anyhow::Result<bool> {
    let _state = crate::config::lock_state_for_write()?;
    let skill_dir = codex_home.join("skills/.system/imagegen");
    let skill_path = skill_dir.join("SKILL.md");
    let script_path = skill_dir.join("scripts/image_gen.py");
    let skill_path_text = crate::platform::portable_path_text(&skill_path);
    let script_path_text = crate::platform::portable_path_text(&script_path);
    let python_command = crate::platform::PYTHON_LAUNCHER;
    let quoted_script = crate::platform::shell_quote(&script_path_text);
    let description = serde_json::to_string(&format!(
        "Read {}, then generate raster images through Codex Mixin.",
        skill_path_text
    ))?;
    let managed_skill = MANAGED_SKILL
        .replace("__DESCRIPTION__", &description)
        .replace("__SKILL_PATH__", &skill_path_text)
        .replace("__PYTHON__", python_command)
        .replace("__SCRIPT_QUOTED__", &quoted_script)
        .replace("__SCRIPT_PATH__", &script_path_text);
    if !skill_path.exists() && !script_path.exists() {
        return Ok(false);
    }
    ensure!(
        skill_path.is_file() && script_path.is_file(),
        "incomplete Codex imagegen skill at {}",
        skill_dir.display()
    );

    let wrapper = MANAGED_WRAPPER.replace(
        "__MIXIN_CONFIG__",
        &serde_json::to_string(&std::path::absolute(crate::config::stored_config_path())?)?,
    );
    let script_changed = install_managed_file(&script_path, &wrapper)?;
    let skill_changed = match install_managed_file(&skill_path, &managed_skill) {
        Ok(changed) => changed,
        Err(error) => {
            if script_changed {
                restore_managed_file(&script_path)?;
            }
            return Err(error);
        }
    };
    Ok(skill_changed || script_changed)
}

pub fn restore_imagegen_skill(codex_home: &Path) -> anyhow::Result<bool> {
    let _state = crate::config::lock_state_for_write()?;
    let skill_dir = codex_home.join("skills/.system/imagegen");
    let skill_restored = restore_managed_file(&skill_dir.join("SKILL.md"))?;
    let script_restored = restore_managed_file(&skill_dir.join("scripts/image_gen.py"))?;
    Ok(skill_restored || script_restored)
}

fn install_managed_file(path: &Path, managed_content: &str) -> anyhow::Result<bool> {
    let current = fs::read_to_string(path)
        .with_context(|| format!("read Codex imagegen file {}", path.display()))?;
    if current.contains(MANAGED_MARKER) {
        return Ok(false);
    }
    if current.contains(MANAGED_PREFIX) {
        ensure!(
            backup_path(path).is_file(),
            "managed Codex imagegen file {} is missing its official backup",
            path.display()
        );
        fs::write(path, managed_content.as_bytes())
            .with_context(|| format!("upgrade managed Codex imagegen file {}", path.display()))?;
        return Ok(true);
    }
    let backup = backup_path(path);
    fs::write(&backup, current.as_bytes())
        .with_context(|| format!("back up Codex imagegen file to {}", backup.display()))?;
    fs::write(path, managed_content.as_bytes())
        .with_context(|| format!("install managed Codex imagegen file {}", path.display()))?;
    Ok(true)
}

fn restore_managed_file(path: &Path) -> anyhow::Result<bool> {
    let backup = backup_path(path);
    if !backup.exists() {
        return Ok(false);
    }
    let current = fs::read_to_string(path)
        .with_context(|| format!("read Codex imagegen file {}", path.display()))?;
    if current.contains(MANAGED_PREFIX) {
        fs::rename(&backup, path).with_context(|| {
            format!(
                "restore Codex imagegen file {} from {}",
                path.display(),
                backup.display()
            )
        })?;
        return Ok(true);
    }
    fs::remove_file(&backup)
        .with_context(|| format!("remove stale imagegen backup {}", backup.display()))?;
    Ok(false)
}

fn backup_path(path: &Path) -> PathBuf {
    let mut backup = path.as_os_str().to_owned();
    backup.push(BACKUP_SUFFIX);
    PathBuf::from(backup)
}

const GUARD_SKILL: &str = r#"---
name: codex-mixin-skill-guardian
description: Restore Codex Mixin managed Skill rewrites after Codex Desktop updates replace system Skills.
---

# Codex Mixin Skill Guardian

Codex Mixin owns the managed ImageGen rewrite. The gateway reconciles it on every startup and after Provider configuration changes.

If a Codex Desktop update replaces the official ImageGen Skill, restart Codex Mixin. The guardian restores the managed rewrite from the Codex Mixin binary without relying on this Skill file as the source of truth.

Do not edit files under `.codex/skills/.system` manually. Change the managed template in Codex Mixin and rebuild the app instead.
"#;

pub fn reconcile_managed_skills(
    codex_home: &Path,
    auxiliary_provider_enabled: bool,
) -> anyhow::Result<bool> {
    let guard_path = codex_home
        .join("skills")
        .join("codex-mixin-skill-guardian")
        .join("SKILL.md");
    let guard_changed =
        crate::platform::write_atomic_if_changed(&guard_path, GUARD_SKILL.as_bytes())
            .with_context(|| {
                format!(
                    "failed to install skill guardian at {}",
                    guard_path.display()
                )
            })?;
    let imagegen_changed = reconcile_imagegen_skill(codex_home, auxiliary_provider_enabled)?;
    Ok(guard_changed || imagegen_changed)
}
