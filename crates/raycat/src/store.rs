//! Каталог состояния. Каталоги 0700, файлы 0600, запись через временный файл и
//! `rename`: читатель видит либо старое содержимое, либо новое целиком.
//!
//! ```text
//! <состояние>/
//!   machine-id                    идентификатор устройства, если он не задан в настройках
//!   xray.json                     конфиг работающего xray
//!   pin.json                      закреплённый вручную узел
//!   speeds.json                   последние замеры скорости по узлам
//!   subscriptions/<ключ>/body     последний рабочий ответ подписки
//!   subscriptions/<ключ>/state.json
//! ```

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{
    DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::log::warn;
use crate::util::{fnv1a, now_unix};

const DIR_MODE: u32 = 0o700;
const FILE_MODE: u32 = 0o600;
const MACHINE_ID_FILE: &str = "machine-id";
/// Верхняя граница размера файлов кэша подписок и закрепления при чтении.
const MAX_STATE_FILE: u64 = 1024 * 1024;
const MAX_CACHED_BODY: u64 = 8 * 1024 * 1024;
const MAX_PIN_FILE: u64 = 64 * 1024;

/// Что известно о подписке между запусками.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct SubState {
    /// Отпечаток ссылки и приложения: ответ годится только для тех же настроек.
    pub(crate) source: String,
    /// Статус и заголовки последнего рабочего ответа.
    pub(crate) status: u16,
    pub(crate) headers: Vec<(String, String)>,
    /// Unix-время получения рабочего ответа; 0 — кэша нет.
    pub(crate) fetched_at: u64,
    pub(crate) next_update: u64,
    pub(crate) last_error: Option<String>,
    /// Сбоев связи или панели подряд: с этой паузой демон повторяет запрос после рестарта.
    pub(crate) failures: u32,
    /// Адрес, на который переехал провайдер (`new-url`, `new-domain`).
    pub(crate) replaced_url: Option<String>,
    /// Когда провайдер назвал новый адрес: старый переезд перестаёт действовать.
    pub(crate) replaced_at: u64,
    pub(crate) fallback_url: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct Store {
    root: PathBuf,
}

impl Store {
    pub(crate) fn open(root: PathBuf) -> Result<Self> {
        create_private_dir(&root)?;
        create_private_dir(&root.join("subscriptions"))?;
        Ok(Self { root })
    }

    /// Только чтение: ничего не создаёт и не меняет права. Для диагностики и `route`.
    pub(crate) fn read_only(root: PathBuf) -> Self {
        Self { root }
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    pub(crate) fn write_file(&self, name: &str, data: &[u8]) -> Result<()> {
        write_atomic(&self.path(name), data)
    }

    /// Идентификатор устройства для подписок без `seed`; создаётся при первом обращении
    /// и больше не меняется.
    pub(crate) fn machine_id(&self) -> Result<String> {
        let path = self.path(MACHINE_ID_FILE);
        match read_machine_id_text(&path) {
            Ok(text) if !text.trim().is_empty() => checked_machine_id(&text, &path),
            // Пустой файл — возможная гонка с другим создателем: коротко ждём дозаписи.
            Ok(_) => read_machine_id_retry(&path),
            Err(error) if error.kind() == io::ErrorKind::NotFound => create_machine_id(&path),
            Err(error) => {
                Err(error).with_context(|| format!("не удалось прочитать {}", path.display()))
            }
        }
    }

    fn subscription_dir(&self, name: &str) -> PathBuf {
        self.root.join("subscriptions").join(key(name))
    }

    /// Состояние подписки и её последний рабочий ответ. Повреждённое состояние
    /// заменяется пустым: подписка просто получится заново.
    pub(crate) fn load(&self, name: &str) -> (SubState, Option<Vec<u8>>) {
        self.load_with(name, true)
    }

    /// То же без предупреждения в журнал: для чтения из `route` без побочных эффектов.
    pub(crate) fn peek(&self, name: &str) -> (SubState, Option<Vec<u8>>) {
        self.load_with(name, false)
    }

    fn load_with(&self, name: &str, warn_corrupt: bool) -> (SubState, Option<Vec<u8>>) {
        let dir = self.subscription_dir(name);
        if !self.cache_dirs_safe(&dir) {
            return (SubState::default(), None);
        }
        let state = read_bounded(&dir.join("state.json"), MAX_STATE_FILE).map_or_else(
            |_| SubState::default(),
            |bytes| {
                serde_json::from_slice(&bytes).unwrap_or_else(|_| {
                    if warn_corrupt {
                        warn!("состояние подписки «{name}» повреждено и будет создано заново");
                    }
                    SubState::default()
                })
            },
        );
        let body = if state.fetched_at > 0 {
            read_bounded(&dir.join("body"), MAX_CACHED_BODY).ok()
        } else {
            None
        };
        (state, body)
    }

    /// Кэш читается только из настоящих каталогов состояния, а не по ссылкам.
    fn cache_dirs_safe(&self, dir: &Path) -> bool {
        let subscriptions = self.root.join("subscriptions");
        [self.root.as_path(), subscriptions.as_path(), dir]
            .iter()
            .all(|path| {
                matches!(
                    fs::symlink_metadata(path),
                    Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink()
                )
            })
    }

    pub(crate) fn save_body(&self, name: &str, body: &[u8]) -> Result<()> {
        let dir = self.subscription_dir(name);
        create_private_dir(&dir)?;
        write_atomic(&dir.join("body"), body)
    }

    pub(crate) fn save_state(&self, name: &str, state: &SubState) -> Result<()> {
        let dir = self.subscription_dir(name);
        create_private_dir(&dir)?;
        let json =
            serde_json::to_vec_pretty(state).context("не удалось сериализовать состояние")?;
        write_atomic(&dir.join("state.json"), &json)
    }

    /// Обновляет только `next_update` в уже существующем состоянии подписки.
    /// Нужен после смены `update_interval`, чтобы рестарт не вернул старый срок.
    pub(crate) fn update_next_update(&self, name: &str, next_update: u64) -> Result<()> {
        let dir = self.subscription_dir(name);
        let path = dir.join("state.json");
        let bytes = match read_bounded(&path, MAX_STATE_FILE) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("не удалось прочитать {}", path.display()));
            }
        };
        let mut state: SubState = serde_json::from_slice(&bytes)
            .with_context(|| format!("не удалось разобрать {}", path.display()))?;
        if state.next_update == next_update {
            return Ok(());
        }
        state.next_update = next_update;
        self.save_state(name, &state)
    }

    /// Закрепление, сделанное через API.
    pub(crate) fn load_pin(&self) -> StoredPin {
        let Ok(bytes) = read_bounded(&self.path(PIN_FILE), MAX_PIN_FILE) else {
            return StoredPin::Absent;
        };
        match serde_json::from_slice::<PinFile>(&bytes) {
            Ok(PinFile { node: Some(id) }) => StoredPin::Node(id),
            Ok(PinFile { node: None }) => StoredPin::Off,
            Err(_) => {
                warn!("файл закрепления {PIN_FILE} повреждён и игнорируется");
                StoredPin::Absent
            }
        }
    }

    pub(crate) fn save_pin(&self, node: Option<&str>) -> Result<()> {
        let json = serde_json::to_vec(&PinFile {
            node: node.map(str::to_owned),
        })
        .context("не удалось сериализовать закрепление")?;
        self.write_file(PIN_FILE, &json)
    }

    /// Последние замеры скорости по стабильному id узла. Повреждённый файл
    /// игнорируется: замеры — подсказка для выбора, а не состояние подписки.
    pub(crate) fn load_speeds(&self) -> BTreeMap<String, StoredSpeed> {
        let Ok(bytes) = read_bounded(&self.path(SPEEDS_FILE), MAX_SPEEDS_FILE) else {
            return BTreeMap::new();
        };
        let Ok(file) = serde_json::from_slice::<SpeedsFile>(&bytes) else {
            warn!("файл замеров скорости {SPEEDS_FILE} повреждён и игнорируется");
            return BTreeMap::new();
        };
        let now = now_unix();
        let mut nodes: BTreeMap<String, StoredSpeed> = file
            .nodes
            .into_iter()
            .filter(|(id, speed)| {
                !id.is_empty() && id.chars().count() <= MAX_SPEED_KEY_CHARS && speed.valid(now)
            })
            .collect();
        if nodes.len() > MAX_SPEED_RECORDS {
            let mut ordered: Vec<(String, StoredSpeed)> = nodes.into_iter().collect();
            ordered.sort_by(|left, right| {
                right
                    .1
                    .measured_at
                    .cmp(&left.1.measured_at)
                    .then_with(|| left.0.cmp(&right.0))
            });
            ordered.truncate(MAX_SPEED_RECORDS);
            nodes = ordered.into_iter().collect();
        }
        nodes
    }

    /// Записывает один замер, сохраняя остальные и ограничивая файл самыми свежими.
    pub(crate) fn save_speed(&self, node: &str, speed: StoredSpeed) -> Result<()> {
        let mut nodes = self.load_speeds();
        // Ключ, который `load_speeds` всё равно отбросит, не должен раздувать файл:
        // иначе один огромный id сделал бы нечитаемыми все замеры.
        if !node.is_empty() && node.chars().count() <= MAX_SPEED_KEY_CHARS {
            nodes.insert(node.to_owned(), speed);
        }
        let mut ordered: Vec<(String, StoredSpeed)> = nodes.into_iter().collect();
        ordered.sort_by(|left, right| {
            right
                .1
                .measured_at
                .cmp(&left.1.measured_at)
                .then_with(|| left.0.cmp(&right.0))
        });
        ordered.truncate(MAX_SPEED_RECORDS);
        let json = bounded_speeds(ordered)?;
        self.write_file(SPEEDS_FILE, &json)
    }
}

const PIN_FILE: &str = "pin.json";
const SPEEDS_FILE: &str = "speeds.json";
const MAX_SPEED_RECORDS: usize = 4_096;
const MAX_SPEEDS_FILE: u64 = 1024 * 1024;
const MAX_SPEED_KEY_CHARS: usize = 512;
/// 100 Гбит/с: заведомо выше бытовых и тестовых линий, но отсекает мусор.
const MAX_SPEED_BITS_PER_SEC: u64 = 100_000_000_000;
/// Допустимое расхождение часов при проверке времени замера.
const SPEED_FUTURE_SKEW_SECS: u64 = 300;

/// Замер скорости узла: биты в секунду и Unix-время замера.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StoredSpeed {
    pub(crate) bits_per_sec: u64,
    pub(crate) measured_at: u64,
}

impl StoredSpeed {
    fn valid(&self, now: u64) -> bool {
        self.bits_per_sec > 0
            && self.bits_per_sec <= MAX_SPEED_BITS_PER_SEC
            && self.measured_at > 0
            && self.measured_at <= now.saturating_add(SPEED_FUTURE_SKEW_SECS)
    }
}

#[derive(Serialize, Deserialize, Default)]
struct SpeedsFile {
    #[serde(default)]
    nodes: BTreeMap<String, StoredSpeed>,
}

fn speeds_json(entries: &[(String, StoredSpeed)]) -> Result<Vec<u8>> {
    let nodes: BTreeMap<String, StoredSpeed> = entries.iter().cloned().collect();
    serde_json::to_vec_pretty(&SpeedsFile { nodes })
        .context("не удалось сериализовать замеры скорости")
}

/// Сериализует самые свежие записи (список уже отсортирован от новых к старым),
/// отбрасывая хвост, пока pretty-JSON не уложится в `MAX_SPEEDS_FILE`.
fn bounded_speeds(mut ordered: Vec<(String, StoredSpeed)>) -> Result<Vec<u8>> {
    let limit = usize::try_from(MAX_SPEEDS_FILE).unwrap_or(usize::MAX);
    let (mut low, mut high) = (0, ordered.len());
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        let json = speeds_json(&ordered[..mid])?;
        if json.len() <= limit {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    ordered.truncate(low);
    speeds_json(&ordered)
}

/// Что сохранено о закреплении узла.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StoredPin {
    /// Файла нет: действует `selection.pin` из настроек.
    Absent,
    /// Закрепление снято: автоматика, даже если в настройках есть `selection.pin`.
    Off,
    /// Закреплён узел «подписка/имя».
    Node(String),
}

#[derive(Serialize, Deserialize)]
struct PinFile {
    node: Option<String>,
}

const MACHINE_ID_READ_ATTEMPTS: usize = 20;
const MACHINE_ID_READ_RETRY: Duration = Duration::from_millis(10);

fn read_machine_id_text(path: &Path) -> io::Result<String> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} не является обычным файлом", path.display()),
        ));
    }
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(text)
}

/// Читает machine-id, переживая короткую гонку с создателем: файл может появиться
/// пустым (старая версия писала прямо в целевой путь) или ещё не быть видимым.
fn read_machine_id_retry(path: &Path) -> Result<String> {
    let mut last_error = None;
    let mut invalid = None;
    for attempt in 0..MACHINE_ID_READ_ATTEMPTS {
        match read_machine_id_text(path) {
            Ok(text) if !text.trim().is_empty() => match checked_machine_id(&text, path) {
                Ok(id) => return Ok(id),
                // Пока файл дописывает другой создатель, можно увидеть его середину.
                Err(error) => invalid = Some(error),
            },
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => last_error = Some(error),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("не удалось прочитать {}", path.display()));
            }
        }
        if attempt + 1 < MACHINE_ID_READ_ATTEMPTS {
            std::thread::sleep(MACHINE_ID_READ_RETRY);
        }
    }
    if let Some(error) = last_error {
        return Err(error).with_context(|| format!("не удалось прочитать {}", path.display()));
    }
    if let Some(error) = invalid {
        return Err(error);
    }
    bail!(
        "файл {} повреждён: ожидается 32 шестнадцатеричных символа; исправьте или удалите его",
        path.display()
    )
}

/// Создаёт machine-id атомарно: temp 0600 + sync, затем `hard_link` на целевой путь.
/// `hard_link` не перезаписывает файл, созданный параллельным процессом: при гонке
/// читаем победивший идентификатор, поэтому у всех один и тот же machine-id.
fn create_machine_id(path: &Path) -> Result<String> {
    let id = random_hex()?;
    let temp = temp_path(path)?;
    let data = format!("{id}\n");
    let result = write_temp(&temp, data.as_bytes()).and_then(|()| fs::hard_link(&temp, path));
    let _ = fs::remove_file(&temp);
    match result {
        Ok(()) => Ok(id),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => read_machine_id_retry(path),
        Err(error) => Err(error).with_context(|| format!("не удалось создать {}", path.display())),
    }
}

/// Имя каталога подписки: безопасные символы имени и отпечаток целого имени. Имя из
/// настроек не может увести запись за пределы каталога состояния.
fn key(name: &str) -> String {
    let readable: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(24)
        .collect();
    format!("{readable}-{:016x}", fnv1a(name.as_bytes()))
}

fn checked_machine_id(text: &str, path: &Path) -> Result<String> {
    let id = text.trim();
    if id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Ok(id.to_owned())
    } else {
        bail!(
            "файл {} повреждён: ожидается 32 шестнадцатеричных символа; исправьте или удалите его",
            path.display()
        )
    }
}

fn random_hex() -> Result<String> {
    let mut bytes = [0u8; 16];
    File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .context("не удалось получить случайные байты из /dev/urandom")?;
    Ok(bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    }))
}

/// Каталог состояния: 0700, без символических ссылок, владелец — текущий пользователь
/// (для root-демона это root). Права меняются через fd уже открытого каталога, поэтому
/// подменить путь между проверкой и `fchmod` нельзя. Владельца не меняем: чужой каталог
/// (например, bind mount с хоста) — ошибка с подсказкой, а не тихий `chown`.
pub(crate) fn create_private_dir(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            bail!(
                "каталог {} — символическая ссылка; каталог состояния не должен быть ссылкой",
                path.display()
            );
        }
        Ok(meta) if !meta.is_dir() => {
            bail!("{} существует и не является каталогом", path.display());
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            DirBuilder::new()
                .recursive(true)
                .mode(DIR_MODE)
                .create(path)
                .with_context(|| format!("не удалось создать каталог {}", path.display()))?;
        }
        Err(error) => {
            return Err(error).with_context(|| format!("не удалось прочитать {}", path.display()));
        }
    }
    let dir =
        open_dir(path).with_context(|| format!("не удалось открыть каталог {}", path.display()))?;
    let meta = dir
        .metadata()
        .with_context(|| format!("не удалось прочитать {}", path.display()))?;
    if !meta.is_dir() {
        bail!("{} существует и не является каталогом", path.display());
    }
    let uid = current_uid();
    if let Some(message) = owner_problem(path, meta.uid(), uid) {
        bail!("{message}");
    }
    if meta.permissions().mode() & 0o777 != DIR_MODE {
        dir.set_permissions(fs::Permissions::from_mode(DIR_MODE))
            .with_context(|| format!("не удалось ограничить права каталога {}", path.display()))?;
    }
    Ok(())
}

/// Открывает каталог, не идя по символической ссылке.
fn open_dir(path: &Path) -> io::Result<File> {
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(path)
}

/// Владелец каталога состояния должен совпадать с пользователем процесса: root-демону
/// нужен root, иначе каталог мог создать кто-то другой.
fn owner_problem(path: &Path, owner: u32, uid: u32) -> Option<String> {
    (owner != uid).then(|| {
        format!(
            "каталог {} принадлежит uid {owner}, а процесс работает от uid {uid}; передайте каталог состояния этому пользователю: chown -R {uid}: {}",
            path.display(),
            path.display()
        )
    })
}

#[allow(unsafe_code)]
fn current_uid() -> u32 {
    // SAFETY: geteuid не принимает аргументов и не может завершиться ошибкой.
    unsafe { libc::geteuid() }
}

fn temp_path(path: &Path) -> Result<PathBuf> {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let dir = path
        .parent()
        .with_context(|| format!("у {} нет каталога", path.display()))?;
    let name = path.file_name().map_or_else(
        || "file".to_owned(),
        |name| name.to_string_lossy().into_owned(),
    );
    Ok(dir.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )))
}

/// Читает обычный файл целиком, но не больше `max` байт и без перехода по
/// символической ссылке. Размер проверяется и по метаданным, и по фактически
/// прочитанным байтам, чтобы файл не мог вырасти между проверкой и чтением.
fn read_bounded(path: &Path, max: u64) -> io::Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} не является обычным файлом", path.display()),
        ));
    }
    if meta.len() > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} слишком большой", path.display()),
        ));
    }
    let mut bytes = Vec::new();
    file.take(max.saturating_add(1)).read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} слишком большой", path.display()),
        ));
    }
    Ok(bytes)
}

fn write_temp(tmp: &Path, data: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(FILE_MODE)
        .open(tmp)?;
    file.write_all(data)?;
    file.sync_all()
}

/// Файл появляется целиком или не меняется совсем; права 0600.
pub(crate) fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = temp_path(path)?;
    let result = write_temp(&tmp, data).and_then(|()| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.with_context(|| format!("не удалось записать {}", path.display()))
}

#[cfg(test)]
pub(crate) fn tests_key(name: &str) -> String {
    key(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn open_creates_private_directories() {
        let temp = TempDir::new("open");
        let root = temp.path().join("a/b/state");
        let store = Store::open(root.clone()).unwrap();
        assert_eq!(store.root(), root);
        assert_eq!(mode(&root), 0o700);
        assert_eq!(mode(&root.join("subscriptions")), 0o700);
    }

    #[test]
    fn open_tightens_an_existing_directory() {
        let temp = TempDir::new("tighten");
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o755)).unwrap();
        Store::open(temp.path().to_path_buf()).unwrap();
        assert_eq!(mode(temp.path()), 0o700);
    }

    #[test]
    fn a_symlinked_state_directory_is_refused() {
        let temp = TempDir::new("symlink-state");
        let real = temp.path().join("real");
        fs::create_dir(&real).unwrap();
        let link = temp.path().join("state");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let error = Store::open(link).unwrap_err();
        assert!(
            error.to_string().contains("символическая ссылка"),
            "{error:#}"
        );
    }

    #[test]
    fn a_symlinked_subscriptions_directory_is_refused() {
        let temp = TempDir::new("symlink-subscriptions");
        let root = temp.path().join("state");
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let elsewhere = temp.path().join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, root.join("subscriptions")).unwrap();
        let error = Store::open(root).unwrap_err();
        assert!(
            error.to_string().contains("символическая ссылка"),
            "{error:#}"
        );
    }

    #[test]
    fn a_file_instead_of_a_state_directory_is_refused() {
        let temp = TempDir::new("state-file");
        let path = temp.path().join("state");
        fs::write(&path, "not a directory").unwrap();
        assert!(create_private_dir(&path).is_err());
    }

    #[test]
    fn the_owner_check_explains_how_to_fix_it() {
        let path = Path::new("/var/lib/raycat");
        assert!(owner_problem(path, 0, 0).is_none());
        let message = owner_problem(path, 1000, 0).unwrap();
        assert!(message.contains("uid 1000"));
        assert!(message.contains("chown -R 0:"));
    }

    #[test]
    fn files_are_private_and_replaced_whole() {
        let temp = TempDir::new("atomic");
        let path = temp.path().join("file");
        write_atomic(&path, b"one").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"one");
        assert_eq!(mode(&path), 0o600);
        write_atomic(&path, b"two two").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two two");
        assert_eq!(mode(&path), 0o600);
        assert_eq!(names(temp.path()), ["file"]);
    }

    #[test]
    fn a_failed_write_leaves_no_temporary_file() {
        let temp = TempDir::new("failed");
        let path = temp.path().join("target");
        fs::create_dir(&path).unwrap();
        assert!(write_atomic(&path, b"data").is_err());
        assert!(path.is_dir());
        assert_eq!(names(temp.path()), ["target"]);
    }

    #[test]
    fn writing_into_a_missing_directory_fails_cleanly() {
        let temp = TempDir::new("missing");
        let path = temp.path().join("nope/file");
        assert!(write_atomic(&path, b"data").is_err());
        assert_eq!(names(temp.path()), Vec::<String>::new());
    }

    #[test]
    fn machine_id_is_created_once_and_private() {
        let temp = TempDir::new("machine");
        let store = Store::open(temp.path().to_path_buf()).unwrap();
        let first = store.machine_id().unwrap();
        assert_eq!(first.len(), 32);
        assert!(first.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_eq!(store.machine_id().unwrap(), first);
        assert_eq!(mode(&temp.path().join("machine-id")), 0o600);
        let reopened = Store::open(temp.path().to_path_buf()).unwrap();
        assert_eq!(reopened.machine_id().unwrap(), first);
    }

    #[test]
    fn a_corrupt_machine_id_is_reported_not_replaced() {
        let temp = TempDir::new("corrupt-id");
        let store = Store::open(temp.path().to_path_buf()).unwrap();
        fs::write(temp.path().join("machine-id"), "not an id").unwrap();
        let error = store.machine_id().unwrap_err();
        assert!(error.to_string().contains("повреждён"));
        assert_eq!(
            fs::read_to_string(temp.path().join("machine-id")).unwrap(),
            "not an id"
        );
    }

    #[test]
    fn concurrent_machine_id_creation_agrees_on_one_id() {
        let temp = TempDir::new("machine-race");
        let store = Store::open(temp.path().to_path_buf()).unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let mut threads = Vec::new();
        for _ in 0..8 {
            let store = store.clone();
            let barrier = std::sync::Arc::clone(&barrier);
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                store.machine_id().unwrap()
            }));
        }
        let mut ids: Vec<String> = threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 1, "параллельные вызовы дали разные id: {ids:?}");
        let id = ids.pop().unwrap();
        assert_eq!(store.machine_id().unwrap(), id);
        assert_eq!(mode(&temp.path().join("machine-id")), 0o600);
        let leftover: Vec<String> = names(temp.path())
            .into_iter()
            .filter(|name| name != "machine-id" && name != "subscriptions")
            .collect();
        assert!(
            leftover.is_empty(),
            "остались временные файлы: {leftover:?}"
        );
    }

    #[test]
    fn an_empty_machine_id_from_a_race_is_read_after_a_short_retry() {
        let temp = TempDir::new("machine-empty-race");
        let store = Store::open(temp.path().to_path_buf()).unwrap();
        let path = temp.path().join("machine-id");
        fs::write(&path, "").unwrap();
        let writer_path = path.clone();
        let valid = "a".repeat(32);
        let written = valid.clone();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            fs::write(&writer_path, format!("{written}\n")).unwrap();
        });
        assert_eq!(store.machine_id().unwrap(), valid);
        writer.join().unwrap();
    }

    #[test]
    fn subscription_state_round_trips() {
        let temp = TempDir::new("roundtrip");
        let store = Store::open(temp.path().to_path_buf()).unwrap();
        let (empty, body) = store.load("основная");
        assert_eq!(empty, SubState::default());
        assert!(body.is_none());

        let state = SubState {
            source: "abc".to_owned(),
            status: 200,
            headers: vec![("Profile-Title".to_owned(), "Тест".to_owned())],
            fetched_at: 1_000,
            next_update: 2_000,
            last_error: Some("сбой".to_owned()),
            failures: 2,
            replaced_url: Some("https://new.example.com/sub/abcd".to_owned()),
            replaced_at: 1_500,
            fallback_url: None,
        };
        store.save_body("основная", b"ss://body").unwrap();
        store.save_state("основная", &state).unwrap();
        let (loaded, body) = store.load("основная");
        assert_eq!(loaded, state);
        assert_eq!(body.as_deref(), Some(b"ss://body".as_slice()));

        let dir = temp.path().join("subscriptions").join(key("основная"));
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&dir.join("body")), 0o600);
        assert_eq!(mode(&dir.join("state.json")), 0o600);
    }

    #[test]
    fn a_body_without_a_fetch_time_is_not_a_cache() {
        let temp = TempDir::new("nocache");
        let store = Store::open(temp.path().to_path_buf()).unwrap();
        store.save_body("s", b"data").unwrap();
        store.save_state("s", &SubState::default()).unwrap();
        assert!(store.load("s").1.is_none());
    }

    #[test]
    fn a_corrupt_state_file_becomes_an_empty_state() {
        let temp = TempDir::new("corrupt-state");
        let store = Store::open(temp.path().to_path_buf()).unwrap();
        store.save_state("s", &SubState::default()).unwrap();
        let path = temp
            .path()
            .join("subscriptions")
            .join(key("s"))
            .join("state.json");
        fs::write(&path, "{ not json").unwrap();
        assert_eq!(store.load("s").0, SubState::default());
    }

    #[test]
    fn the_pin_survives_a_reopen_and_can_be_switched_off() {
        let temp = TempDir::new("pin");
        let store = Store::open(temp.path().to_path_buf()).unwrap();
        assert_eq!(store.load_pin(), StoredPin::Absent);

        store.save_pin(Some("основная/NL-1")).unwrap();
        assert_eq!(mode(&temp.path().join("pin.json")), 0o600);
        let reopened = Store::open(temp.path().to_path_buf()).unwrap();
        assert_eq!(
            reopened.load_pin(),
            StoredPin::Node("основная/NL-1".to_owned())
        );

        store.save_pin(None).unwrap();
        assert_eq!(store.load_pin(), StoredPin::Off);
    }

    #[test]
    fn a_corrupt_pin_file_is_ignored() {
        let temp = TempDir::new("pin-corrupt");
        let store = Store::open(temp.path().to_path_buf()).unwrap();
        fs::write(temp.path().join("pin.json"), "{ not json").unwrap();
        assert_eq!(store.load_pin(), StoredPin::Absent);
    }

    #[test]
    fn speed_measurements_round_trip_privately_and_ignore_corruption() {
        let temp = TempDir::new("speeds");
        let store = Store::open(temp.path().to_path_buf()).unwrap();
        assert!(store.load_speeds().is_empty());
        let first = StoredSpeed {
            bits_per_sec: 95_300_000,
            measured_at: 1_790_000_000,
        };
        store.save_speed("main/NL-1", first.clone()).unwrap();
        assert_eq!(mode(&temp.path().join("speeds.json")), 0o600);
        let loaded = store.load_speeds();
        assert_eq!(loaded.get("main/NL-1"), Some(&first));

        let second = StoredSpeed {
            bits_per_sec: 12_500_000,
            measured_at: 1_790_000_100,
        };
        store.save_speed("backup/DE-1", second.clone()).unwrap();
        let loaded = store.load_speeds();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded.get("main/NL-1"), Some(&first));
        assert_eq!(loaded.get("backup/DE-1"), Some(&second));

        fs::write(temp.path().join("speeds.json"), "{ not json").unwrap();
        assert!(store.load_speeds().is_empty());
    }

    #[test]
    fn speed_storage_keeps_newest_entries_under_the_encoded_file_limit() {
        let temp = TempDir::new("speeds-encoded-limit");
        let store = Store::open(temp.path().to_path_buf()).unwrap();
        let path = temp.path().join("speeds.json");
        let limit = usize::try_from(MAX_SPEEDS_FILE).unwrap();
        let max_records = u64::try_from(MAX_SPEED_RECORDS).unwrap();
        let key = |index: u64| {
            let prefix = format!("main/{index:05}-");
            format!("{prefix}{}", "x".repeat(MAX_SPEED_KEY_CHARS - prefix.len()))
        };
        let build = |count: u64| -> BTreeMap<String, StoredSpeed> {
            (0..count)
                .map(|index| {
                    (
                        key(index),
                        StoredSpeed {
                            bits_per_sec: 1_000_000,
                            measured_at: 1_000 + index,
                        },
                    )
                })
                .collect()
        };
        let (mut low, mut high) = (0_u64, max_records);
        while low < high {
            let mid = low + (high - low).div_ceil(2);
            let json = serde_json::to_vec_pretty(&SpeedsFile { nodes: build(mid) }).unwrap();
            if json.len() <= limit {
                low = mid;
            } else {
                high = mid - 1;
            }
        }
        let base_count = low;
        assert!(
            base_count > 1 && base_count < max_records,
            "граница должна быть по размеру файла, а не по числу записей: {base_count}"
        );
        let base = serde_json::to_vec_pretty(&SpeedsFile {
            nodes: build(base_count),
        })
        .unwrap();
        assert!(base.len() <= limit, "{}", base.len());
        fs::write(&path, &base).unwrap();

        let newest = StoredSpeed {
            bits_per_sec: 2_000_000,
            measured_at: 1_000 + base_count,
        };
        store.save_speed(&key(base_count), newest.clone()).unwrap();
        let written = fs::read(&path).unwrap();
        assert!(
            written.len() <= limit,
            "файл {} байт превысил лимит {limit}",
            written.len()
        );
        let loaded = store.load_speeds();
        assert_eq!(loaded.len(), usize::try_from(base_count).unwrap());
        assert_eq!(loaded.get(&key(base_count)), Some(&newest));
        assert!(loaded.contains_key(&key(base_count - 1)));
        assert!(
            !loaded.contains_key(&key(0)),
            "самый старый замер должен быть отброшен"
        );
    }

    #[test]
    fn a_single_oversized_speed_key_does_not_break_the_measurements_file() {
        let temp = TempDir::new("speeds-huge-key");
        let store = Store::open(temp.path().to_path_buf()).unwrap();
        let kept = StoredSpeed {
            bits_per_sec: 1_000_000,
            measured_at: 1_000,
        };
        store.save_speed("main/ok", kept.clone()).unwrap();
        let huge = "x".repeat(usize::try_from(MAX_SPEEDS_FILE).unwrap() + 1024);
        store
            .save_speed(
                &huge,
                StoredSpeed {
                    bits_per_sec: 2_000_000,
                    measured_at: 2_000,
                },
            )
            .unwrap();
        let bytes = fs::read(temp.path().join("speeds.json")).unwrap();
        assert!(u64::try_from(bytes.len()).unwrap() <= MAX_SPEEDS_FILE);
        let loaded = store.load_speeds();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded.get("main/ok"), Some(&kept));
    }

    #[test]
    fn speed_measurements_keep_only_the_newest_records() {
        let temp = TempDir::new("speeds-limit");
        let store = Store::open(temp.path().to_path_buf()).unwrap();
        let mut nodes = BTreeMap::new();
        for index in 0..MAX_SPEED_RECORDS {
            nodes.insert(
                format!("main/N{index}"),
                StoredSpeed {
                    bits_per_sec: 1_000_000,
                    measured_at: 1_000 + index as u64,
                },
            );
        }
        let json = serde_json::to_vec(&SpeedsFile { nodes }).unwrap();
        fs::write(temp.path().join("speeds.json"), json).unwrap();
        store
            .save_speed(
                "main/new",
                StoredSpeed {
                    bits_per_sec: 2_000_000,
                    measured_at: 9_999,
                },
            )
            .unwrap();
        let loaded = store.load_speeds();
        assert_eq!(loaded.len(), MAX_SPEED_RECORDS);
        assert!(loaded.contains_key("main/new"));
        assert!(!loaded.contains_key("main/N0"));
        assert!(loaded.contains_key("main/N1"));
    }

    #[test]
    fn cache_reads_reject_symlinks_and_oversized_files() {
        let temp = TempDir::new("cache-bounds");
        let store = Store::open(temp.path().to_path_buf()).unwrap();
        let state = SubState {
            source: "abc".to_owned(),
            status: 200,
            fetched_at: 1_000,
            ..SubState::default()
        };
        store.save_state("s", &state).unwrap();
        store.save_body("s", b"ss://body").unwrap();
        assert_eq!(store.peek("s").1.as_deref(), Some(b"ss://body".as_slice()));

        let dir = temp.path().join("subscriptions").join(key("s"));
        let body = dir.join("body");
        let file = File::create(&body).unwrap();
        file.set_len(MAX_CACHED_BODY + 1).unwrap();
        let (loaded, bytes) = store.peek("s");
        assert_eq!(loaded, state);
        assert!(bytes.is_none());

        let target = temp.path().join("target-body");
        fs::write(&target, b"ss://secret").unwrap();
        fs::remove_file(&body).unwrap();
        std::os::unix::fs::symlink(&target, &body).unwrap();
        let (_, bytes) = store.peek("s");
        assert!(bytes.is_none());

        let state_path = dir.join("state.json");
        let real_state = temp.path().join("real-state.json");
        fs::write(&real_state, serde_json::to_vec(&state).unwrap()).unwrap();
        fs::remove_file(&state_path).unwrap();
        std::os::unix::fs::symlink(&real_state, &state_path).unwrap();
        let (loaded, bytes) = store.peek("s");
        assert_eq!(loaded, SubState::default());
        assert!(bytes.is_none());

        fs::remove_file(&state_path).unwrap();
        let file = File::create(&state_path).unwrap();
        file.set_len(MAX_STATE_FILE + 1).unwrap();
        assert_eq!(store.peek("s"), (SubState::default(), None));
    }

    #[test]
    fn speed_storage_bounds_file_size_entries_and_values() {
        let temp = TempDir::new("speeds-bounds");
        let store = Store::open(temp.path().to_path_buf()).unwrap();
        let path = temp.path().join("speeds.json");

        let file = File::create(&path).unwrap();
        file.set_len(MAX_SPEEDS_FILE + 1).unwrap();
        assert!(store.load_speeds().is_empty());

        let mut nodes = BTreeMap::new();
        for index in 0..(MAX_SPEED_RECORDS + 200) {
            nodes.insert(
                format!("main/N{index}"),
                StoredSpeed {
                    bits_per_sec: 1_000_000,
                    measured_at: 1_000 + index as u64,
                },
            );
        }
        fs::write(&path, serde_json::to_vec(&SpeedsFile { nodes }).unwrap()).unwrap();
        let loaded = store.load_speeds();
        assert_eq!(loaded.len(), MAX_SPEED_RECORDS);
        assert!(loaded.contains_key(&format!("main/N{}", MAX_SPEED_RECORDS + 199)));
        assert!(!loaded.contains_key("main/N0"));

        let now = now_unix();
        let mut nodes = BTreeMap::new();
        for (id, bits_per_sec, measured_at) in [
            ("main/good", 1_000_000, now),
            ("main/skew", 1_000_000, now + 60),
            ("main/future", 1_000_000, now + 3_600),
            ("main/absurd", u64::MAX, now),
            ("main/zero", 0, now),
            ("main/old", 1_000_000, 0),
        ] {
            nodes.insert(
                id.to_owned(),
                StoredSpeed {
                    bits_per_sec,
                    measured_at,
                },
            );
        }
        nodes.insert(
            "x".repeat(MAX_SPEED_KEY_CHARS + 1),
            StoredSpeed {
                bits_per_sec: 1_000_000,
                measured_at: now,
            },
        );
        fs::write(&path, serde_json::to_vec(&SpeedsFile { nodes }).unwrap()).unwrap();
        let loaded = store.load_speeds();
        assert!(loaded.contains_key("main/good"));
        assert!(loaded.contains_key("main/skew"));
        for rejected in ["main/future", "main/absurd", "main/zero", "main/old"] {
            assert!(!loaded.contains_key(rejected), "{rejected}");
        }
        assert_eq!(loaded.len(), 2);
    }

    #[allow(unsafe_code)]
    fn make_fifo(path: &Path) {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt as _;
        let name = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `name` — валидная NUL-терминированная строка; mkfifo создаёт файл по пути.
        let result = unsafe { libc::mkfifo(name.as_ptr(), 0o600) };
        assert_eq!(result, 0, "mkfifo: {}", io::Error::last_os_error());
    }

    #[test]
    fn fifo_reads_are_refused_without_blocking() {
        let temp = TempDir::new("store-fifo");
        let fifo = temp.path().join("fifo");
        make_fifo(&fifo);
        let error = read_bounded(&fifo, MAX_STATE_FILE).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(
            error.to_string().contains("не является обычным файлом"),
            "{error}"
        );

        let store = Store::open(temp.path().to_path_buf()).unwrap();
        make_fifo(&store.path(MACHINE_ID_FILE));
        let error = store.machine_id().unwrap_err();
        assert!(
            format!("{error:#}").contains("не является обычным файлом"),
            "{error:#}"
        );
    }

    #[test]
    fn keys_are_safe_and_distinct() {
        for name in ["..", "../../etc", "a/b", "имя", "with space", ""] {
            let key = key(name);
            assert!(
                !key.contains('/') && !key.contains('.') && !key.contains(' '),
                "{key}"
            );
            assert!(key.len() <= 24 + 17, "{key}");
        }
        assert_eq!(key("основная"), key("основная"));
        assert_ne!(key("а"), key("б"));
        assert_ne!(key("a"), key("A"));
    }
}
