use std::collections::BTreeMap;
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use crate::envvars;
use crate::error::{Error, Problems};
use crate::model::Config;
use crate::raw::Raw;
use crate::secure::{self, OpenError};
use crate::suggest;
use crate::validate;

/// Переменные окружения: `std::env::vars().collect()`.
pub type Env = BTreeMap<String, String>;

const MAX_FILE_BYTES: u64 = 1 << 20;

impl Config {
    /// Файл: явный путь, иначе `RAYCAT_CONFIG`; без файла настройки берутся
    /// из окружения. Ошибки проверки собираются списком. `root` — процесс работает
    /// от root: от этого зависит подсказка, если файл не читается.
    pub fn load(path: Option<&Path>, env: &Env, root: bool) -> Result<Self, Error> {
        match settings_path(path, env) {
            Some(file) => {
                let (text, warnings) = read(&file, root)?;
                let mut config = Self::from_toml_str_with_root(&text, env, root)?;
                config.warnings.extend(warnings);
                Ok(config)
            }
            None => Self::from_toml_str_with_root("", env, root),
        }
    }

    pub fn from_toml_str(text: &str, env: &Env) -> Result<Self, Error> {
        Self::from_toml_str_with_root(text, env, false)
    }

    /// То же, что [`Config::from_toml_str`], с явным признаком root: от него зависят
    /// проверки владельца, режима и символических ссылок у `url_file` и `auth_file`.
    pub fn from_toml_str_with_root(text: &str, env: &Env, root: bool) -> Result<Self, Error> {
        if !u64::try_from(text.len()).is_ok_and(|len| len <= MAX_FILE_BYTES) {
            return Err(Error::Parse("файл настроек больше 1 МиБ".to_owned()));
        }
        let mut raw = parse(text)?;
        let mut problems = Problems::default();
        envvars::apply(&mut raw, env, &mut problems);
        validate::build(&raw, problems, root)
    }
}

/// Файл настроек: явный путь, иначе `RAYCAT_CONFIG`. `None` — файла нет, настройки берутся
/// из окружения.
pub(crate) fn settings_path(path: Option<&Path>, env: &Env) -> Option<PathBuf> {
    path.map(Path::to_path_buf)
        .or_else(|| envvars::value(env, envvars::CONFIG).map(PathBuf::from))
}

/// Читает файл настроек. Для root-демона файл, доступный на запись группе или всем,
/// отклоняется: иначе его содержимое (включая `xray.path` и ссылку подписки) мог бы
/// подменить другой пользователь. Владелец, отличный от root, — предупреждение: так
/// выглядит файл, смонтированный в Docker с хоста (см. README).
pub(crate) fn read(path: &Path, root: bool) -> Result<(String, Vec<String>), Error> {
    let fail = |source: io::Error| Error::Read {
        path: path.to_path_buf(),
        source,
        root,
    };
    let (file, metadata) = match secure::open_checked(path, root) {
        Ok((file, metadata)) => (file, metadata),
        Err(OpenError::Io(source)) => return Err(fail(source)),
        Err(OpenError::Insecure(message)) => {
            return Err(Error::Insecure {
                path: path.to_path_buf(),
                message,
            });
        }
    };
    let mut warnings = Vec::new();
    if root {
        if let Some(message) = unsafe_mode(path, metadata.permissions().mode()) {
            return Err(Error::Insecure {
                path: path.to_path_buf(),
                message,
            });
        }
        if let Some(warning) = owner_warning(path, metadata.uid()) {
            warnings.push(warning);
        }
    }
    let mut text = String::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(fail)?;
    if u64::try_from(text.len()).is_ok_and(|len| len > MAX_FILE_BYTES) {
        return Err(Error::Parse("файл настроек больше 1 МиБ".to_owned()));
    }
    Ok((text, warnings))
}

/// Текст файла настроек с теми же root-проверками и лимитом 1 `МиБ`, что у [`Config::load`].
pub fn read_file_text(path: &Path, root: bool) -> Result<(String, Vec<String>), Error> {
    read(path, root)
}

/// root-демон не должен читать файл, который может изменить кто-то ещё.
fn unsafe_mode(path: &Path, mode: u32) -> Option<String> {
    secure::private_file_problem(path, mode)
}

/// Файл из Docker-тома принадлежит пользователю хоста. Это предупреждение, а не отказ:
/// иначе документированный сценарий с `./raycat:/etc/raycat` перестал бы работать.
fn owner_warning(path: &Path, owner: u32) -> Option<String> {
    (owner != 0).then(|| {
        format!(
            "файл настроек {} принадлежит uid {owner}, а не root; так бывает при монтировании тома из Docker. Владелец может изменить настройки, которые демон запустит от root, — убедитесь, что это доверенный пользователь",
            path.display()
        )
    })
}

/// Сообщение разбора не содержит значений: в них могут быть ссылка или seed,
/// поэтому вместо цитаты toml берётся только номер строки и имя ключа.
fn parse(text: &str) -> Result<Raw, Error> {
    toml::from_str(text).map_err(|error| {
        let meaning = describe(error.message());
        let message = match error.span() {
            Some(span) => {
                let (line, key) = locate(text, span.start);
                match key {
                    Some(key) => format!("строка {line} ({key}): {meaning}"),
                    None => format!("строка {line}: {meaning}"),
                }
            }
            None => meaning,
        };
        Error::Parse(message)
    })
}

fn describe(message: &str) -> String {
    if let Some(rest) = message.strip_prefix("unknown field `") {
        return unknown_key(rest);
    }
    if let Some(name) = message
        .strip_prefix("missing field `")
        .and_then(|rest| rest.split('`').next())
    {
        format!("не хватает обязательного ключа «{name}»")
    } else if message.starts_with("duplicate key") {
        "ключ указан дважды".to_owned()
    } else if message.starts_with("invalid type") || message.starts_with("invalid value") {
        "значение неподходящего типа или вне допустимого набора".to_owned()
    } else {
        format!("ошибка синтаксиса TOML ({message})")
    }
}

/// `rest` — сообщение serde после «unknown field»: имя ключа и перечень допустимых ключей
/// этой секции (часть «expected one of»). Подсказка выбирается из этого перечня.
fn unknown_key(rest: &str) -> String {
    let (name, tail) = rest.split_once('`').unwrap_or((rest, ""));
    let expected: Vec<&str> = tail.split('`').skip(1).step_by(2).collect();
    match suggest::nearest(name, &expected) {
        Some(near) => format!("неизвестный ключ «{name}» — может быть, «{near}»?"),
        None => format!("неизвестный ключ «{name}»"),
    }
}

fn locate(text: &str, offset: usize) -> (usize, Option<&str>) {
    let before = text.get(..offset.min(text.len())).unwrap_or_default();
    let line_number = before.matches('\n').count() + 1;
    let line_start = before.rfind('\n').map_or(0, |index| index + 1);
    let key = text
        .get(line_start..)
        .and_then(|rest| rest.lines().next())
        .and_then(|line| line.split_once('='))
        .map(|(key, _)| key.trim())
        .filter(|key| {
            !key.is_empty()
                && key
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        });
    (line_number, key)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("raycat-load-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    #[test]
    fn a_group_or_world_writable_config_is_refused_for_root() {
        let dir = scratch("mode");
        let path = dir.join("config.toml");
        fs::write(&path, "old = 1\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o664)).unwrap();
        let error = read(&path, true).unwrap_err();
        assert!(matches!(error, Error::Insecure { .. }), "{error}");
        assert!(error.to_string().contains("chmod 600"), "{error}");

        // Для root недостаточно запретить только запись: чтение секретов группой
        // и остальными тоже отклоняется.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let error = read(&path, true).unwrap_err();
        assert!(matches!(error, Error::Insecure { .. }), "{error}");
        assert!(error.to_string().contains("chmod 600"), "{error}");

        // Пользователю собственный файл с такими правами читать можно.
        assert_eq!(read(&path, false).unwrap().0, "old = 1\n");

        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read(&path, true).unwrap().0, "old = 1\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn root_refuses_a_writable_parent_directory_and_a_symlink_path() {
        let dir = scratch("parent");
        let path = dir.join("config.toml");
        fs::write(&path, "old = 1\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o777)).unwrap();
        let error = read(&path, true).unwrap_err();
        assert!(matches!(error, Error::Insecure { .. }), "{error}");
        assert!(error.to_string().contains("каталог"), "{error}");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();

        let link = dir.join("link.toml");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let error = read(&link, true).unwrap_err();
        assert!(matches!(error, Error::Insecure { .. }), "{error}");
        assert!(error.to_string().contains("ссылк"), "{error}");

        // Пользовательский режим симлинк по-прежнему читает.
        assert_eq!(read(&link, false).unwrap().0, "old = 1\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_mode_check_rejects_any_group_or_other_access() {
        let path = Path::new("/etc/raycat/config.toml");
        for mode in [0o600, 0o400, 0o700] {
            assert_eq!(unsafe_mode(path, mode), None, "{mode:o}");
        }
        for mode in [0o644, 0o640, 0o604, 0o664, 0o646, 0o606, 0o777] {
            assert!(unsafe_mode(path, mode).is_some(), "{mode:o}");
        }
    }

    #[test]
    fn a_foreign_owner_is_a_warning_not_an_error() {
        let path = Path::new("/etc/raycat/config.toml");
        assert!(owner_warning(path, 0).is_none());
        let warning = owner_warning(path, 1000).unwrap();
        assert!(warning.contains("uid 1000"));
        assert!(warning.contains("Docker"));
    }

    #[test]
    fn load_appends_the_file_warning_to_the_config() {
        let dir = scratch("warnings");
        let path = dir.join("config.toml");
        fs::write(
            &path,
            "[[subscription]]\nurl = \"https://sub.example.com/x/abcd\"\napp = \"happ\"\nplatform = \"windows\"\n",
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

        let owner = fs::metadata(&path).unwrap().uid();
        let config = Config::load(Some(&path), &Env::new(), true).unwrap();
        if owner == 0 {
            assert_eq!(config.warnings, Vec::<String>::new());
        } else {
            assert!(
                config
                    .warnings
                    .iter()
                    .any(|warning| warning.contains("uid"))
            );
        }
        let user = Config::load(Some(&path), &Env::new(), false).unwrap();
        assert_eq!(user.warnings, Vec::<String>::new());
        let _ = fs::remove_dir_all(&dir);
    }
}
