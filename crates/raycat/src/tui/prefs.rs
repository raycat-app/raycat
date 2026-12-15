//! Настройки вида TUI в `tui.toml`. Это не настройки демона: их меняет только сам
//! интерфейс, а настройки демона идут через его API.

use std::fs;
use std::fs::OpenOptions;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use raycat_config::Env;
use serde::Deserialize;

use crate::names::NameStyle;

const FILE: &str = "tui.toml";

/// Сколько цветов использовать: `auto` — по возможностям терминала и фону.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ColorMode {
    #[default]
    Auto,
    Ansi16,
    Ansi256,
    None,
}

impl ColorMode {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value.trim().to_lowercase().as_str() {
            "auto" | "авто" => Some(Self::Auto),
            "16" | "ansi16" => Some(Self::Ansi16),
            "256" | "ansi256" => Some(Self::Ansi256),
            "none" | "no" | "нет" => Some(Self::None),
            _ => None,
        }
    }

    /// Значение в `tui.toml`.
    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Ansi16 => "16",
            Self::Ansi256 => "256",
            Self::None => "none",
        }
    }

    /// Значение для строки «Настроек».
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Auto => "авто",
            Self::Ansi16 => "16 цветов",
            Self::Ansi256 => "256 цветов",
            Self::None => "без цвета",
        }
    }

    /// Следующее значение по кругу; порядок тот же, что в файле.
    pub(crate) fn next(self) -> Self {
        match self {
            Self::Auto => Self::Ansi16,
            Self::Ansi16 => Self::Ansi256,
            Self::Ansi256 => Self::None,
            Self::None => Self::Auto,
        }
    }
}

/// Вид интерфейса: значки в именах, маски скрытых узлов и палитра.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Prefs {
    pub(crate) names: NameStyle,
    pub(crate) hidden: Vec<String>,
    pub(crate) colors: ColorMode,
}

#[derive(Deserialize)]
struct File {
    names: Option<String>,
    hidden: Option<String>,
    colors: Option<String>,
}

/// Пустая переменная считается незаданной.
fn set<'a>(env: &'a Env, key: &str) -> Option<&'a str> {
    env.get(key)
        .map(String::as_str)
        .filter(|value| !value.is_empty())
}

/// `$XDG_CONFIG_HOME/raycat/tui.toml`, иначе `~/.config/raycat/tui.toml`.
pub(crate) fn path(env: &Env) -> Option<PathBuf> {
    if let Some(dir) = set(env, "XDG_CONFIG_HOME")
        && Path::new(dir).is_absolute()
    {
        return Some(Path::new(dir).join("raycat").join(FILE));
    }
    set(env, "HOME").map(|home| Path::new(home).join(".config/raycat").join(FILE))
}

/// Что прочитано из `tui.toml`: вид и, если файл повреждён, предупреждение.
pub(crate) struct Loaded {
    pub(crate) prefs: Prefs,
    pub(crate) warning: Option<String>,
}

/// Вид из файла; без файла — значения по умолчанию.
#[cfg(test)]
pub(crate) fn load(path: &Path) -> Prefs {
    load_with_warning(path).prefs
}

/// Вид из файла и предупреждение, если файл повреждён. Повреждённый TOML не теряется:
/// перед возвратом умолчаний он копируется в `tui.toml.bak`.
pub(crate) fn load_with_warning(path: &Path) -> Loaded {
    let Ok(text) = fs::read_to_string(path) else {
        return Loaded {
            prefs: Prefs::default(),
            warning: None,
        };
    };
    match toml::from_str::<File>(&text) {
        Ok(file) => Loaded {
            prefs: from_file(file),
            warning: None,
        },
        Err(error) => {
            let backup = backup_path(path);
            let warning = if fs::copy(path, &backup).is_ok() {
                format!(
                    "Файл вида TUI повреждён ({error}); копия сохранена в {}",
                    backup.display()
                )
            } else {
                format!("Файл вида TUI повреждён ({error}); копию сохранить не удалось")
            };
            Loaded {
                prefs: Prefs::default(),
                warning: Some(warning),
            }
        }
    }
}

fn backup_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".bak");
    PathBuf::from(name)
}

#[cfg(test)]
fn parse(text: &str) -> Prefs {
    toml::from_str::<File>(text).map_or_else(|_| Prefs::default(), from_file)
}

fn from_file(file: File) -> Prefs {
    let names = file
        .names
        .as_deref()
        .and_then(NameStyle::parse)
        .unwrap_or_default();
    let colors = file
        .colors
        .as_deref()
        .and_then(ColorMode::parse)
        .unwrap_or_default();
    let hidden = file.hidden.map_or_else(Vec::new, |list| split_masks(&list));
    Prefs {
        names,
        hidden,
        colors,
    }
}

/// Маски через запятую; пробелы по краям и пустые элементы отбрасываются.
pub(crate) fn split_masks(text: &str) -> Vec<String> {
    text.split(',')
        .map(str::trim)
        .filter(|mask| !mask.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Сохранения в `tui.toml` идут по очереди: два быстрых переключения не должны
/// гоняться за один файл.
static SAVE_LOCK: Mutex<()> = Mutex::new(());
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Атомарная запись: временный файл в том же каталоге, fsync, rename, fsync каталога.
pub(crate) fn save(path: &Path, prefs: &Prefs) -> io::Result<()> {
    let _guard = SAVE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir)?;
    let name = path.file_name().map_or_else(
        || std::ffi::OsString::from("tui.toml"),
        std::ffi::OsStr::to_os_string,
    );
    let sequence = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut temp_name = std::ffi::OsString::from(".");
    temp_name.push(&name);
    temp_name.push(format!(".tmp.{}.{sequence}", std::process::id()));
    let temp = dir.join(temp_name);
    let result = write_atomic(&temp, path, dir, &text(prefs));
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn write_atomic(temp: &Path, path: &Path, dir: &Path, text: &str) -> io::Result<()> {
    {
        let mut file = OpenOptions::new().write(true).create_new(true).open(temp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
    }
    fs::rename(temp, path)?;
    let dir = fs::File::open(dir)?;
    dir.sync_all()
}

fn text(prefs: &Prefs) -> String {
    format!(
        "names = \"{}\"\nhidden = \"{}\"\ncolors = \"{}\"\n",
        prefs.names.key(),
        escape(&prefs.hidden.join(", ")),
        prefs.colors.key()
    )
}

/// Строка для TOML: кавычки и обратная косая черта экранируются.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '"' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Env {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn the_file_follows_xdg_then_home() {
        let xdg = env(&[("XDG_CONFIG_HOME", "/xdg/conf"), ("HOME", "/home/u")]);
        assert_eq!(path(&xdg), Some(PathBuf::from("/xdg/conf/raycat/tui.toml")));
        let relative = env(&[("XDG_CONFIG_HOME", "conf"), ("HOME", "/home/u")]);
        assert_eq!(
            path(&relative),
            Some(PathBuf::from("/home/u/.config/raycat/tui.toml"))
        );
        assert_eq!(path(&env(&[])), None);
    }

    #[test]
    fn a_saved_style_is_read_back() {
        assert_eq!(parse("names = \"as-is\"\n").names, NameStyle::AsIs);
        assert_eq!(parse("names = \"country\"\n").names, NameStyle::Country);
    }

    #[test]
    fn anything_unclear_means_the_defaults() {
        assert_eq!(parse(""), Prefs::default());
        assert_eq!(parse("names = \"флаги\""), Prefs::default());
        assert_eq!(parse("names = [broken"), Prefs::default());
        assert_eq!(parse("colors = \"16m\""), Prefs::default());
    }

    #[test]
    fn every_color_mode_is_read_and_written() {
        for mode in [
            ColorMode::Auto,
            ColorMode::Ansi16,
            ColorMode::Ansi256,
            ColorMode::None,
        ] {
            let prefs = Prefs {
                colors: mode,
                ..Prefs::default()
            };
            assert_eq!(ColorMode::parse(mode.key()), Some(mode), "{mode:?}");
            assert_eq!(parse(&text(&prefs)).colors, mode, "{mode:?}");
        }
        assert_eq!(
            parse("colors = \"16\"").colors,
            ColorMode::Ansi16,
            "явные 16 цветов"
        );
        assert_eq!(parse("colors = \"none\"").colors, ColorMode::None);
        assert_eq!(ColorMode::Auto.next(), ColorMode::Ansi16);
        assert_eq!(ColorMode::None.next(), ColorMode::Auto);
    }

    #[test]
    fn masks_are_split_by_commas() {
        let prefs = parse("hidden = \"Обход*,  Резерв* , \"\n");
        assert_eq!(prefs.hidden, ["Обход*", "Резерв*"]);
        assert_eq!(split_masks("  , "), Vec::<String>::new());
    }

    #[test]
    fn what_is_saved_comes_back_unchanged() {
        let prefs = Prefs {
            names: NameStyle::AsIs,
            hidden: vec!["Обход*".to_owned(), "a\"b\\c".to_owned()],
            colors: ColorMode::Ansi16,
        };
        assert_eq!(parse(&text(&prefs)), prefs);
    }

    #[test]
    fn a_broken_file_is_backed_up_and_reported() {
        let temp = crate::testing::TempDir::new("prefs-broken");
        let path = temp.path().join("tui.toml");
        let broken = "names = [broken\n";
        assert!(fs::write(&path, broken).is_ok());
        let loaded = load_with_warning(&path);
        assert_eq!(loaded.prefs, Prefs::default());
        let warning = loaded.warning.as_deref().unwrap_or_default();
        assert!(warning.contains("повреждён"), "{warning}");
        let backup = temp.path().join("tui.toml.bak");
        assert_eq!(fs::read_to_string(&backup).ok().as_deref(), Some(broken));
        // Новое сохранение не затирает резервную копию повреждённого файла.
        let prefs = Prefs {
            names: NameStyle::AsIs,
            hidden: Vec::new(),
            colors: ColorMode::None,
        };
        assert!(save(&path, &prefs).is_ok());
        assert_eq!(fs::read_to_string(&backup).ok().as_deref(), Some(broken));
        assert_eq!(load(&path), prefs);
    }

    #[test]
    fn concurrent_saves_leave_one_valid_file_and_no_temp_files() {
        let temp = crate::testing::TempDir::new("prefs-save");
        let path = temp.path().join("raycat").join("tui.toml");
        let modes = [
            (NameStyle::Country, ColorMode::Auto),
            (NameStyle::AsIs, ColorMode::Ansi16),
            (NameStyle::Country, ColorMode::Ansi256),
            (NameStyle::AsIs, ColorMode::None),
        ];
        std::thread::scope(|scope| {
            for round in 0..8 {
                for (index, (names, colors)) in modes.iter().enumerate() {
                    let path = path.clone();
                    let prefs = Prefs {
                        names: *names,
                        hidden: vec![format!("mask-{round}-{index}")],
                        colors: *colors,
                    };
                    scope.spawn(move || {
                        assert!(save(&path, &prefs).is_ok());
                    });
                }
            }
        });
        let loaded = load_with_warning(&path);
        assert!(loaded.warning.is_none(), "{:?}", loaded.warning);
        assert_eq!(loaded.prefs.hidden.len(), 1);
        let entries = fs::read_dir(path.parent().unwrap_or(temp.path()));
        if let Ok(entries) = entries {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                assert!(!name.contains(".tmp."), "остался временный файл {name}");
            }
        }
    }
}
