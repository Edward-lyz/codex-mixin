//! Desktop language preference and locale resolution.

use std::path::PathBuf;
use std::sync::{OnceLock, RwLock};

use anyhow::Context as _;
use serde::{Deserialize, Serialize};

const PREFERENCE_FILE: &str = "desktop-preferences.json";

static CURRENT_PREFERENCE: OnceLock<RwLock<LanguagePreference>> = OnceLock::new();

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum LanguagePreference {
    Auto,
    English,
    #[serde(rename = "zh-CN")]
    Chinese,
}

impl Default for LanguagePreference {
    fn default() -> Self {
        Self::Auto
    }
}

#[derive(Debug, Deserialize, Serialize)]
struct StoredPreferences {
    language: LanguagePreference,
}

impl LanguagePreference {
    pub(crate) fn locale(self) -> &'static str {
        match self {
            Self::Auto => system_locale(),
            Self::English => "en",
            Self::Chinese => "zh-CN",
        }
    }
}

pub(crate) fn preference_path() -> Option<PathBuf> {
    dirs::config_dir().map(|directory| directory.join("codex-mixin").join(PREFERENCE_FILE))
}

pub(crate) fn load() -> LanguagePreference {
    preference_path().map_or_else(LanguagePreference::default, |path| load_from(&path))
}

fn load_from(path: &std::path::Path) -> LanguagePreference {
    let Ok(bytes) = std::fs::read(path) else {
        return LanguagePreference::default();
    };
    serde_json::from_slice::<StoredPreferences>(&bytes)
        .map(|stored| stored.language)
        .unwrap_or_default()
}

pub(crate) fn save(language: LanguagePreference) -> anyhow::Result<()> {
    let path = preference_path().context("resolve desktop preference path")?;
    save_to(&path, language)
}

fn save_to(path: &std::path::Path, language: LanguagePreference) -> anyhow::Result<()> {
    let directory = path
        .parent()
        .context("desktop preference path has no parent directory")?;
    std::fs::create_dir_all(directory).context("create desktop preference directory")?;
    let mut file = tempfile::NamedTempFile::new_in(directory)
        .context("create temporary desktop language preference")?;
    serde_json::to_writer(&mut file, &StoredPreferences { language })
        .context("write desktop language preference")?;
    file.persist(path)
        .map_err(|error| error.error)
        .context("replace desktop language preference")
        .map(|_| ())
}

fn current_preference() -> &'static RwLock<LanguagePreference> {
    CURRENT_PREFERENCE.get_or_init(|| RwLock::new(LanguagePreference::default()))
}

pub(crate) fn current() -> LanguagePreference {
    current_preference()
        .read()
        .map(|preference| *preference)
        .unwrap_or_default()
}

pub(crate) fn apply(language: LanguagePreference) {
    if let Ok(mut preference) = current_preference().write() {
        *preference = language;
    }
    rust_i18n::set_locale(language.locale());
}

pub(crate) fn initialize() {
    apply(load());
}

fn system_locale() -> &'static str {
    locale_for_system(sys_locale::get_locale().as_deref())
}

fn locale_for_system(locale: Option<&str>) -> &'static str {
    locale
        .filter(|locale| locale.starts_with("zh"))
        .map_or("en", |_| "zh-CN")
}

#[cfg(test)]
mod tests {
    use super::LanguagePreference;

    #[test]
    fn explicit_languages_use_supported_locales() {
        assert_eq!(LanguagePreference::English.locale(), "en");
        assert_eq!(LanguagePreference::Chinese.locale(), "zh-CN");
    }

    #[test]
    fn system_language_supports_chinese_and_falls_back_to_english() {
        assert_eq!(super::locale_for_system(Some("zh-Hans")), "zh-CN");
        assert_eq!(super::locale_for_system(Some("fr-FR")), "en");
        assert_eq!(super::locale_for_system(None), "en");
    }

    #[test]
    fn stored_preference_uses_a_stable_json_shape() {
        let json = serde_json::to_string(&super::StoredPreferences {
            language: LanguagePreference::Chinese,
        })
        .expect("serialize language preference");
        assert_eq!(json, r#"{"language":"zh-CN"}"#);
    }

    #[test]
    fn manual_preference_is_saved_and_loaded() {
        let directory = tempfile::tempdir().expect("create temporary preference directory");
        let path = directory.path().join("desktop-preferences.json");
        super::save_to(&path, LanguagePreference::English).expect("save preference");
        assert_eq!(super::load_from(&path), LanguagePreference::English);
        super::save_to(&path, LanguagePreference::Chinese).expect("replace preference");
        assert_eq!(super::load_from(&path), LanguagePreference::Chinese);
    }

    #[cfg(unix)]
    #[test]
    fn failed_write_preserves_existing_preference() {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir().expect("create temporary preference directory");
        let path = directory.path().join("desktop-preferences.json");
        super::save_to(&path, LanguagePreference::Chinese).expect("save initial preference");
        let mut permissions = std::fs::metadata(directory.path())
            .expect("read preference directory permissions")
            .permissions();
        permissions.set_mode(0o555);
        std::fs::set_permissions(directory.path(), permissions)
            .expect("make preference directory read-only");
        let result = super::save_to(&path, LanguagePreference::English);
        let mut restored = std::fs::metadata(directory.path())
            .expect("read read-only preference directory permissions")
            .permissions();
        restored.set_mode(0o755);
        std::fs::set_permissions(directory.path(), restored)
            .expect("restore preference directory permissions");

        assert!(result.is_err());
        assert_eq!(super::load_from(&path), LanguagePreference::Chinese);
    }

    #[test]
    fn missing_or_corrupt_preferences_use_automatic_language() {
        let directory = tempfile::tempdir().expect("create temporary preference directory");
        let missing = directory.path().join("missing.json");
        assert_eq!(super::load_from(&missing), LanguagePreference::Auto);

        let corrupt = directory.path().join("corrupt.json");
        std::fs::write(&corrupt, b"not json").expect("write corrupt preference");
        assert_eq!(super::load_from(&corrupt), LanguagePreference::Auto);
    }
}
