//! Native desktop application registration. The OS owns application lookup;
//! these bridges only serialize its answers for the platform-neutral core.
//! No vendor program is launched to discover an application or its version.

use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::Context;
use serde::{Deserialize, Serialize};

use super::agent_cli::run_command;

/// Desktop products, independent of any command-line installation.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DesktopApp {
    Codex,
    ClaudeDesktop,
    Antigravity,
    Dsh,
    OpenCode,
    OpenChamber,
    Goose,
    #[cfg(windows)]
    GrokBuildPrivateInference,
    Zed,
    VsCode,
    VsCodeInsiders,
    VsCodium,
    Air,
    Reasonix,
    Qoder,
    QoderCn,
    ZCode,
    WorkBuddy,
    CodeBuddy,
    Pencil,
    PiRoam,
    T3Code,
    Hanako,
    Alma,
    Cindy,
    CrommaCode,
}

impl DesktopApp {
    const ALL: &'static [Self] = &[
        Self::Codex,
        Self::ClaudeDesktop,
        Self::Antigravity,
        Self::Dsh,
        Self::OpenCode,
        Self::OpenChamber,
        Self::Goose,
        #[cfg(windows)]
        Self::GrokBuildPrivateInference,
        Self::Zed,
        Self::VsCode,
        Self::VsCodeInsiders,
        Self::VsCodium,
        Self::Air,
        Self::Reasonix,
        Self::Qoder,
        Self::QoderCn,
        Self::ZCode,
        Self::WorkBuddy,
        Self::CodeBuddy,
        Self::Pencil,
        Self::PiRoam,
        Self::T3Code,
        Self::Hanako,
        Self::Alma,
        Self::Cindy,
        Self::CrommaCode,
    ];

    fn names(self) -> &'static [&'static str] {
        match self {
            Self::Codex => &["Codex", "ChatGPT"],
            Self::ClaudeDesktop => &["Claude", "Claude Desktop"],
            Self::Antigravity => &["Antigravity"],
            Self::Dsh => &["DeepSeek Harness"],
            Self::OpenCode => &["OpenCode", "opencode"],
            Self::OpenChamber => &["OpenChamber"],
            Self::Goose => &["Goose", "goose"],
            #[cfg(windows)]
            Self::GrokBuildPrivateInference => &[
                "Grok Build Private Inference",
                "Grok Build Private Inference (User)",
            ],
            Self::Zed => &["Zed", "Zed Preview"],
            Self::VsCode => &[
                "Visual Studio Code",
                "Microsoft Visual Studio Code",
                "Microsoft Visual Studio Code (User)",
            ],
            Self::VsCodeInsiders => &[
                "Visual Studio Code - Insiders",
                "Microsoft Visual Studio Code Insiders",
                "Microsoft Visual Studio Code Insiders (User)",
            ],
            Self::VsCodium => &["VSCodium", "VSCodium (User)"],
            Self::Air => &["Air", "JetBrains Air"],
            Self::Reasonix => &["Reasonix", "DeepSeek Reasonix"],
            Self::Qoder => &["Qoder"],
            Self::QoderCn => &["Qoder CN", "QoderCN"],
            Self::ZCode => &["ZCode"],
            Self::WorkBuddy => &["WorkBuddy"],
            Self::CodeBuddy => &["CodeBuddy"],
            Self::Pencil => &["Pencil"],
            Self::PiRoam => &["Pi Roam"],
            Self::T3Code => &["T3 Code", "T3Code"],
            Self::Hanako => &["Hanako"],
            Self::Alma => &["Alma"],
            Self::Cindy => &["Cindy", "CindyGlobal"],
            Self::CrommaCode => &["CrommaCode", "Cromma Code"],
        }
    }

    fn identifiers(self) -> &'static [&'static str] {
        match self {
            Self::Codex => &[
                "com.openai.chat",
                "com.openai.codex",
                "OpenAI.ChatGPT-Desktop",
                "OpenAI.Codex",
            ],
            Self::ClaudeDesktop => &["com.anthropic.claudefordesktop", "Claude"],
            Self::Antigravity => &["com.google.antigravity", "antigravity"],
            Self::Zed => &["dev.zed.Zed", "dev.zed.Zed-Preview", "zed"],
            Self::VsCode => &["com.microsoft.VSCode", "code"],
            Self::VsCodeInsiders => &["com.microsoft.VSCodeInsiders", "code-insiders"],
            Self::VsCodium => &["com.vscodium", "codium"],
            Self::Cindy => &[
                "com.xd.cindycn",
                "com.xd.cindyglobal",
                "cindy",
                "cindyglobal",
            ],
            Self::CrommaCode => &["ai.cromma.bees"],
            Self::PiRoam => &["com.earendil.pi-roam"],
            // LaunchServices also resolves registered application names;
            // GIO and Windows expose the native display names directly.
            _ => &[],
        }
    }

    fn executables(self) -> &'static [&'static str] {
        match self {
            Self::VsCode => &["Code.exe"],
            Self::VsCodeInsiders => &["Code - Insiders.exe"],
            Self::VsCodium => &["VSCodium.exe"],
            Self::Dsh => &["DeepSeek Harness.exe"],
            Self::ClaudeDesktop => &["Claude.exe"],
            Self::Antigravity => &["Antigravity.exe"],
            Self::Codex => &["Codex.exe", "ChatGPT.exe"],
            Self::Cindy => &["Cindy.exe", "CindyGlobal.exe"],
            Self::Zed => &["zed.exe"],
            _ => &[],
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
struct NativeDesktopApp {
    app: DesktopApp,
    path: PathBuf,
    version: Option<String>,
}

#[derive(Default, Deserialize)]
struct NativeInventory {
    apps: Vec<NativeDesktopApp>,
    #[serde(default)]
    errors: Vec<String>,
}

/// A registered application can be installed even without version metadata.
/// The path is an application location, never a runnable CLI contract.
pub fn desktop_app_installation(
    app: DesktopApp,
) -> anyhow::Result<Option<(PathBuf, Option<String>)>> {
    let inventory = native_inventory()?;
    if let Some(entry) = inventory.apps.iter().find(|entry| entry.app == app) {
        return Ok(Some((entry.path.clone(), entry.version.clone())));
    }
    anyhow::ensure!(
        inventory.errors.is_empty(),
        "{}",
        inventory.errors.join("; ")
    );
    Ok(None)
}

fn native_inventory() -> anyhow::Result<&'static NativeInventory> {
    // A CLI invocation is a snapshot. Concurrent agent inspections share
    // one native query rather than spawning one inventory process per row.
    static INVENTORY: OnceLock<Result<NativeInventory, String>> = OnceLock::new();
    INVENTORY
        .get_or_init(|| query_native_inventory().map_err(|error| format!("{error:#}")))
        .as_ref()
        .map_err(|error| anyhow::anyhow!("{error}"))
}

#[cfg(windows)]
pub(super) fn registered_codex_cli_candidates() -> impl Iterator<Item = PathBuf> {
    native_inventory()
        .into_iter()
        .flat_map(|inventory| &inventory.apps)
        .filter(|entry| entry.app == DesktopApp::Codex && entry.path.is_dir())
        .map(|entry| entry.path.join("app/resources/codex.exe"))
}

fn query_native_inventory() -> anyhow::Result<NativeInventory> {
    let queries: Vec<_> = DesktopApp::ALL
        .iter()
        .map(|app| {
            serde_json::json!({
                "app": app, "names": app.names(), "identifiers": app.identifiers(),
                "executables": app.executables(),
            })
        })
        .collect();
    let mut command = native_inventory_command()?;
    command.env("CODEX_MIXIN_APP_QUERIES", serde_json::to_string(&queries)?);
    super::prepare_background_command(&mut command);
    let output = run_command(
        command,
        Duration::from_secs(10),
        "native application inventory",
    )?;
    read_native_inventory(&output.stdout)
}

fn read_native_inventory(stdout: &str) -> anyhow::Result<NativeInventory> {
    let mut inventory: NativeInventory =
        serde_json::from_str(stdout.trim()).context("invalid native application inventory")?;
    // Registration may outlive an uninstall. Do not promote stale entries or
    // missing metadata into a fabricated installed version.
    inventory
        .apps
        .retain(|entry| entry.path.is_absolute() && entry.path.exists());
    for entry in &mut inventory.apps {
        entry.version = entry
            .version
            .take()
            .filter(|value| !value.trim().is_empty());
    }
    Ok(inventory)
}

#[cfg(target_os = "macos")]
fn native_inventory_command() -> anyhow::Result<Command> {
    let mut command = Command::new("/usr/bin/osascript");
    command.args(["-l", "JavaScript", "-e", r#"
ObjC.import('AppKit');
var queries = JSON.parse(ObjC.unwrap($.NSProcessInfo.processInfo.environment.objectForKey('CODEX_MIXIN_APP_QUERIES')));
var workspace = $.NSWorkspace.sharedWorkspace;
var apps = [], errors = [];
queries.forEach(function(query) {
    var locations = [];
    query.identifiers.forEach(function(identifier) {
        var url = workspace.URLForApplicationWithBundleIdentifier(identifier);
        if (url && !url.isNil()) locations.push(ObjC.unwrap(url.path));
    });
    query.names.forEach(function(name) {
        var path = workspace.fullPathForApplication(name);
        if (path && !path.isNil()) locations.push(ObjC.unwrap(path));
    });
    locations.filter(function(path, index) { return locations.indexOf(path) === index; }).forEach(function(path) {
        var bundle = $.NSBundle.bundleWithPath(path);
        if (!bundle || bundle.isNil()) return;
        var value = bundle.objectForInfoDictionaryKey('CFBundleShortVersionString');
        apps.push({app:query.app, path:path, version:value && !value.isNil() ? ObjC.unwrap(value) : null});
    });
});
JSON.stringify({apps:apps, errors:errors});
"#]);
    Ok(command)
}

#[cfg(windows)]
fn native_inventory_command() -> anyhow::Result<Command> {
    // The Registry provider and Appx cmdlet call the native registration and
    // PackageManager APIs, including per-user/MSIX installs. No disk scan.
    let mut command = Command::new(super::system_powershell()?);
    command.args(["-NoProfile", "-NonInteractive", "-Command", r#"
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
$queries = ConvertFrom-Json $env:CODEX_MIXIN_APP_QUERIES
$apps = [System.Collections.Generic.List[object]]::new()
$errors = [System.Collections.Generic.List[string]]::new()
$roots = @('HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall',
    'HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall',
    'HKLM:\Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall')
foreach ($root in $roots) {
    try {
        if (!(Test-Path -LiteralPath $root)) { continue }
        $keys = @(Get-ChildItem -LiteralPath $root)
    } catch { $errors.Add('Windows uninstall registration could not be enumerated'); continue }
    foreach ($key in $keys) {
        try {
            $item = Get-ItemProperty -LiteralPath $key.PSPath
        } catch { $errors.Add('A Windows uninstall registration could not be read'); continue }
        foreach ($query in $queries) { try {
            $isGrokPrivate = $query.app -eq 'grok-build-private-inference'
            $isWorkBuddy = $query.app -eq 'work-buddy'
            if ($isGrokPrivate) {
                if ($item.DisplayName -notmatch '^Grok Build Private Inference(?: \(User\))?(?: [0-9]+(?:\.[0-9]+)+)?$') { continue }
            } elseif ($isWorkBuddy) {
                # WorkBuddy's installer appends its version to the uninstall DisplayName.
                if ($item.DisplayName -notmatch '^WorkBuddy(?: [0-9]+(?:\.[0-9]+)+)?$') { continue }
            } elseif ($query.names -notcontains $item.DisplayName) { continue }
            $location = [Environment]::ExpandEnvironmentVariables([string]$item.InstallLocation)
            $icon = [Environment]::ExpandEnvironmentVariables([string]$item.DisplayIcon)
            $icon = ($icon -replace ',\s*-?\d+$', '').Trim('"')
            $programs = @($query.executables) + @($query.names | ForEach-Object { "$_.exe" })
            # This executable name is valid only under the positively matched
            # Grok Build Private Inference Uninstall entry, not generic App Paths.
            if ($isGrokPrivate) { $programs += 'Cursor.exe' }
            $program = $null
            if ($icon -and (Test-Path -LiteralPath $icon -PathType Leaf) -and [IO.Path]::GetExtension($icon) -eq '.exe') {
                $program = $icon
            } elseif ($location) {
                foreach ($name in $programs) {
                    $candidate = Join-Path $location $name
                    if (Test-Path -LiteralPath $candidate -PathType Leaf) { $program = $candidate; break }
                }
            }
            if (!$program) { continue }
            $version = (Get-Item -LiteralPath $program).VersionInfo.ProductVersion
            if (!$version) { $version = [string]$item.DisplayVersion }
            $apps.Add(@{app=$query.app;path=$program;version=$version})
        } catch { $errors.Add('A registered Windows application could not be inspected') } }
    }
}
foreach ($root in @('HKCU:\Software\Microsoft\Windows\CurrentVersion\App Paths',
    'HKLM:\Software\Microsoft\Windows\CurrentVersion\App Paths',
    'HKLM:\Software\WOW6432Node\Microsoft\Windows\CurrentVersion\App Paths')) {
    try {
        if (!(Test-Path -LiteralPath $root)) { continue }
    } catch { $errors.Add('Windows App Paths registration is unavailable'); continue }
    foreach ($query in $queries) {
        foreach ($name in $query.executables) { try {
            $key = Join-Path $root $name
            if (!(Test-Path -LiteralPath $key)) { continue }
            $program = [Environment]::ExpandEnvironmentVariables([string](Get-Item -LiteralPath $key).GetValue('')).Trim('"')
            if (!$program -or !(Test-Path -LiteralPath $program -PathType Leaf)) { continue }
            $version = (Get-Item -LiteralPath $program).VersionInfo.ProductVersion
            $apps.Add(@{app=$query.app;path=$program;version=$version})
        } catch { $errors.Add('A Windows App Paths registration could not be inspected') } }
    }
}
try {
    foreach ($package in Get-AppxPackage) {
        foreach ($query in $queries) { try {
            if (($query.identifiers -notcontains $package.Name) -and ($query.names -notcontains $package.Name)) { continue }
            if (!$package.InstallLocation -or !(Test-Path -LiteralPath $package.InstallLocation -PathType Container)) { continue }
            $apps.Add(@{app=$query.app;path=$package.InstallLocation;version=$package.Version.ToString()})
        } catch { $errors.Add('A Windows packaged application could not be inspected') } }
    }
} catch { $errors.Add('Windows packaged application registration is unavailable') }
ConvertTo-Json -Compress -Depth 5 @{apps=@($apps.ToArray());errors=@($errors.ToArray() | Sort-Object -Unique)}
"#]);
    Ok(command)
}

#[cfg(target_os = "linux")]
fn native_inventory_command() -> anyhow::Result<Command> {
    // GObject introspection keeps the musl CLI independent of a dynamically
    // linked GLib. The desktop's own GIO binding reads .desktop registrations.
    // No custom parser for desktop files, Exec quoting or XDG precedence.
    let mut command = Command::new("/usr/bin/python3");
    command.args(["-I", "-c", r#"
import json, os
try:
    import gi
    gi.require_version('Gio', '2.0')
    from gi.repository import Gio, GLib
except (ImportError, ValueError):
    print(json.dumps({'apps': [], 'errors': ['Native desktop discovery requires the system Python GIO binding (python3-gi)']}))
    raise SystemExit(0)
queries = json.loads(os.environ['CODEX_MIXIN_APP_QUERIES'])
apps = []
for app in Gio.AppInfo.get_all():
    if not isinstance(app, Gio.DesktopAppInfo):
        continue
    executable = app.get_executable()
    if not executable or not GLib.find_program_in_path(executable):
        continue
    identifier = app.get_id() or ''
    names = [app.get_name(), app.get_string('Name') or '']
    for query in queries:
        if not any(identifier == value or identifier == value + '.desktop' for value in query['identifiers']) and not any(name.casefold() == value.casefold() for name in names for value in query['names']):
            continue
        path = app.get_filename()
        if path:
            version = app.get_string('X-AppImage-Version') or app.get_string('X-Version')
            apps.append({'app': query['app'], 'path': path, 'version': version})
print(json.dumps({'apps': apps, 'errors': []}))
"#]);
    Ok(command)
}

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
fn native_inventory_command() -> anyhow::Result<Command> {
    anyhow::bail!("native desktop application registration is unavailable on this OS")
}
