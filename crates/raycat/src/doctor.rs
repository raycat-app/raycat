//! `raycat doctor`: диагностика без побочных эффектов. Не создаёт каталоги состояния и
//! machine-id, не берёт блокировку правил и ничего не меняет в nftables. Работает даже
//! с битым файлом настроек: проверки состояния, демона и окружения идут независимо.

use std::ffi::CString;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Read as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::ArgMatches;
use raycat_config::{Config, Env, Mode, TcpCongestion};
use raycat_netfilter::Rules;
use raycat_proto::{
    Mode as ApiMode, Status as DaemonStatus, SubscriptionStatus, Tunnel, XrayStatus,
};
use serde::Serialize;

use crate::cli;
use crate::client::{Client, ClientError};
use crate::paths;
use crate::plan;
use crate::render;
use crate::tuning::{self, Decision as CongestionDecision};
use crate::util::{format_date, format_duration, local_zone, mask_links, now_unix, sanitize};
use crate::xray;

const DAEMON_TIMEOUT: Duration = Duration::from_secs(3);
const GATEWAY_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CACHED_XRAY: u64 = 16 * 1024 * 1024;
const MAX_MACHINE_ID_FILE: u64 = 128;
const EXPIRY_WARN_SECS: u64 = 3 * 86_400;

const GROUPS: [(&str, &str); 6] = [
    ("config", "Настройки"),
    ("state", "Каталог состояния"),
    ("daemon", "Демон"),
    ("xray", "xray"),
    ("gateway", "Шлюз и перехват"),
    ("tuning", "Производительность и DNS"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CheckStatus {
    Ok,
    Warn,
    Fail,
}

impl CheckStatus {
    fn label(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::Warn => "ВНИМАНИЕ",
            Self::Fail => "ОШИБКА",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Check {
    pub(crate) group: &'static str,
    pub(crate) name: &'static str,
    pub(crate) title: &'static str,
    pub(crate) status: CheckStatus,
    pub(crate) message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) hint: Option<String>,
}

impl Check {
    fn new(
        group: &'static str,
        name: &'static str,
        title: &'static str,
        status: CheckStatus,
        message: impl Into<String>,
    ) -> Self {
        Self {
            group,
            name,
            title,
            status,
            message: sanitize(&message.into()),
            hint: None,
        }
    }

    fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(sanitize(&hint.into()));
        self
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Report {
    pub(crate) ok: bool,
    pub(crate) failures: usize,
    pub(crate) warnings: usize,
    pub(crate) checks: Vec<Check>,
}

impl Report {
    fn new(checks: Vec<Check>) -> Self {
        let failures = checks
            .iter()
            .filter(|check| check.status == CheckStatus::Fail)
            .count();
        let warnings = checks
            .iter()
            .filter(|check| check.status == CheckStatus::Warn)
            .count();
        Self {
            ok: failures == 0,
            failures,
            warnings,
            checks,
        }
    }
}

/// Внешние проверки, которые в тестах подменяются без root, nftables, xray и демона.
pub(crate) trait Probes {
    fn daemon_status(&self, socket: &Path) -> Result<DaemonStatus, ClientError>;
    fn xray_binary(&self, path: &Path) -> Result<(), String>;
    fn xray_config(&self, bin: &Path, config: &Path) -> Result<(), String>;
    fn rules_installed(&self, rules: &Rules) -> bool;
    fn dns_leak(&self) -> Option<String>;
    fn congestion(&self, setting: &TcpCongestion) -> CongestionDecision;
    fn udp_buffers(&self) -> Option<String>;
}

struct SystemProbes;

impl Probes for SystemProbes {
    fn daemon_status(&self, socket: &Path) -> Result<DaemonStatus, ClientError> {
        let client = Client::with_timeout(socket.to_path_buf(), DAEMON_TIMEOUT);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| {
                ClientError::Io(io::Error::other(format!(
                    "не удалось запустить среду выполнения: {error}"
                )))
            })?;
        runtime.block_on(async {
            tokio::time::timeout(DAEMON_TIMEOUT, client.status())
                .await
                .map_err(|_| ClientError::TimedOut)?
        })
    }

    fn xray_binary(&self, path: &Path) -> Result<(), String> {
        if paths::is_root() {
            xray::check_bin(path, true).map_err(|error| format!("{error:#}"))
        } else {
            user_xray_binary(path)
        }
    }

    fn xray_config(&self, bin: &Path, config: &Path) -> Result<(), String> {
        // Наружу отдаём только факт отказа: вывод xray может содержать адреса и ключи.
        match xray::test_config(bin, config) {
            Ok(()) => Ok(()),
            Err(error) => {
                let text = format!("{error:#}");
                if text.starts_with("xray отклонил конфиг") {
                    Err("xray run -test отклонил кэшированный конфиг".to_owned())
                } else {
                    Err("не удалось запустить xray: проверьте путь и права на запуск".to_owned())
                }
            }
        }
    }

    fn rules_installed(&self, rules: &Rules) -> bool {
        raycat_netfilter::is_installed(rules)
    }

    fn dns_leak(&self) -> Option<String> {
        raycat_netfilter::dns_leak()
    }

    fn congestion(&self, setting: &TcpCongestion) -> CongestionDecision {
        tuning::congestion(setting)
    }

    fn udp_buffers(&self) -> Option<String> {
        tuning::udp_buffers_warning()
    }
}

/// Файл xray от обычного пользователя: существует, обычный файл и исполняемый
/// для текущего процесса. Root-политику проверяет `xray::check_bin`, она к чужому
/// файлу неприменима.
fn user_xray_binary(path: &Path) -> Result<(), String> {
    let meta = fs::metadata(path)
        .map_err(|error| format!("не удалось прочитать {}: {error}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{} не является обычным файлом", path.display()));
    }
    if !has_execute_access(path) {
        return Err(format!(
            "{} не исполняется: нет права на запуск",
            path.display()
        ));
    }
    Ok(())
}

#[allow(unsafe_code)]
fn has_execute_access(path: &Path) -> bool {
    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `path` — корректная NUL-терминированная строка; `faccessat` не
    // удерживает переданный указатель после возврата.
    unsafe { libc::faccessat(libc::AT_FDCWD, path.as_ptr(), libc::X_OK, libc::AT_EACCESS) == 0 }
}

/// Скрывает ссылки в тексте от демона или провайдера и управляющие символы.
fn scrub(text: &str, config: Option<&Config>) -> String {
    let masked = mask_links(text);
    match config {
        Some(config) => {
            let urls: Vec<&str> = config
                .subscriptions
                .iter()
                .map(|subscription| subscription.url.expose())
                .collect();
            sanitize(&raycat_subscription::redact_in(&masked, &urls))
        }
        None => sanitize(&masked),
    }
}

fn config_checks(file: Option<&Path>, env: &Env, root: bool) -> (Vec<Check>, Option<Config>) {
    let mut checks = Vec::new();
    let loaded = Config::load(file, env, root);
    match &loaded {
        Ok(config) => {
            let source = file.map_or_else(
                || "настройки из окружения".to_owned(),
                |path| format!("файл {}", path.display()),
            );
            checks.push(Check::new(
                "config",
                "config.load",
                "Загрузка настроек",
                CheckStatus::Ok,
                format!(
                    "{source}: настройки прочитаны, подписок {}, {}",
                    config.subscriptions.len(),
                    plan::describe_mode(config)
                ),
            ));
        }
        Err(error) => {
            checks.push(
                Check::new(
                    "config",
                    "config.load",
                    "Загрузка настроек",
                    CheckStatus::Fail,
                    scrub(&error.to_string(), None),
                )
                .with_hint("исправьте файл настроек и повторите raycat doctor"),
            );
        }
    }

    if let Some(path) = file {
        checks.extend(config_permission_check(path, root));
    } else {
        checks.push(Check::new(
            "config",
            "config.permissions",
            "Права файла настроек",
            CheckStatus::Ok,
            "файл настроек не задан: используются переменные окружения",
        ));
    }

    if let Ok(config) = &loaded {
        if config.warnings.is_empty() {
            checks.push(Check::new(
                "config",
                "config.warnings",
                "Предупреждения настроек",
                CheckStatus::Ok,
                "предупреждений нет",
            ));
        } else {
            let text = config
                .warnings
                .iter()
                .map(|warning| scrub(warning, Some(config)))
                .collect::<Vec<_>>()
                .join("; ");
            checks.push(
                Check::new(
                    "config",
                    "config.warnings",
                    "Предупреждения настроек",
                    CheckStatus::Warn,
                    text,
                )
                .with_hint("лишние или неприменимые ключи не действуют; уберите их из файла"),
            );
        }
    }

    (checks, loaded.ok())
}

fn config_permission_check(path: &Path, root: bool) -> Vec<Check> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Vec::new(),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            return vec![
                Check::new(
                    "config",
                    "config.permissions",
                    "Права файла настроек",
                    CheckStatus::Fail,
                    format!("нет доступа к файлу настроек {}: {error}", path.display()),
                )
                .with_hint("запустите через sudo: sudo raycat doctor"),
            ];
        }
        Err(error) => {
            return vec![Check::new(
                "config",
                "config.permissions",
                "Права файла настроек",
                CheckStatus::Warn,
                format!(
                    "не удалось проверить права файла настроек {}: {error}",
                    path.display()
                ),
            )];
        }
    };
    if meta.file_type().is_symlink() && !root {
        return vec![config_symlink_check(path)];
    }
    vec![config_meta_check(path, &meta, root)]
}

/// Не-root читатель следует по ссылке, поэтому проверяем её цель и её права,
/// а не сам факт символической ссылки.
fn config_symlink_check(path: &Path) -> Check {
    let name = "config.permissions";
    let title = "Права файла настроек";
    match fs::metadata(path) {
        Ok(target) => {
            let check = config_meta_check(path, &target, false);
            if check.status != CheckStatus::Ok {
                return check;
            }
            let mode = target.permissions().mode() & 0o777;
            Check::new(
                "config",
                "config.permissions",
                "Права файла настроек",
                CheckStatus::Ok,
                format!(
                    "{}: символическая ссылка ведёт на обычный файл с правами {mode:03o}",
                    path.display()
                ),
            )
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Check::new(
            "config",
            name,
            title,
            CheckStatus::Warn,
            format!(
                "файл настроек {} — символическая ссылка, цель не найдена: {error}",
                path.display()
            ),
        )
        .with_hint("исправьте ссылку или укажите существующий файл настроек"),
        Err(error) => Check::new(
            "config",
            name,
            title,
            CheckStatus::Warn,
            format!(
                "не удалось проверить цель ссылки {}: {error}",
                path.display()
            ),
        )
        .with_hint("запустите через sudo: sudo raycat doctor"),
    }
}

fn config_meta_check(path: &Path, meta: &fs::Metadata, root: bool) -> Check {
    let name = "config.permissions";
    let title = "Права файла настроек";
    if meta.file_type().is_symlink() {
        if root {
            return Check::new(
                "config",
                name,
                title,
                CheckStatus::Fail,
                format!("файл настроек {} — символическая ссылка", path.display()),
            )
            .with_hint("root-демон не ходит по ссылкам; используйте обычный файл с правами 600");
        }
        return Check::new(
            "config",
            name,
            title,
            CheckStatus::Warn,
            format!(
                "файл настроек {} — символическая ссылка; проверьте цель и её права",
                path.display()
            ),
        )
        .with_hint("используйте обычный файл с правами 600 или проверьте цель ссылки");
    }
    if !meta.is_file() {
        return Check::new(
            "config",
            name,
            title,
            CheckStatus::Fail,
            format!("{} не является обычным файлом", path.display()),
        )
        .with_hint("укажите в --config обычный файл настроек");
    }
    let mode = meta.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        return Check::new(
            "config",
            name,
            title,
            CheckStatus::Fail,
            format!(
                "файл {} доступен группе или остальным (права {mode:03o}); внутри ссылка подписки и путь xray",
                path.display()
            ),
        )
        .with_hint(format!("chmod 600 {}", path.display()));
    }
    let uid = meta.uid();
    let current = paths::euid();
    if root && uid != 0 {
        return Check::new(
            "config",
            name,
            title,
            CheckStatus::Warn,
            format!(
                "файл {} принадлежит uid {uid}, а не root; владелец может изменить настройки демона",
                path.display()
            ),
        )
        .with_hint(format!("chown 0:0 {}", path.display()));
    }
    if !root && uid != current && uid != 0 {
        return Check::new(
            "config",
            name,
            title,
            CheckStatus::Warn,
            format!(
                "файл {} принадлежит uid {uid}, а процесс работает от uid {current}",
                path.display()
            ),
        )
        .with_hint(format!(
            "передайте файл своему пользователю: chown {current}: {}",
            path.display()
        ));
    }
    Check::new(
        "config",
        name,
        title,
        CheckStatus::Ok,
        format!("{}: права {mode:03o}", path.display()),
    )
}

fn state_checks(env: &Env, root: bool) -> (Vec<Check>, Option<PathBuf>) {
    let path = match paths::state_dir(env, root) {
        Ok(path) => path,
        Err(error) => {
            let check = Check::new(
                "state",
                "state.directory",
                "Каталог состояния",
                CheckStatus::Fail,
                format!("не удалось определить каталог состояния: {error}"),
            )
            .with_hint("задайте RAYCAT_STATE_DIR или HOME");
            return (vec![check], None);
        }
    };
    let (checks, inspectable) = state_path_checks(&path, root);
    (checks, inspectable.then_some(path))
}

/// Возвращает проверки и признак того, что в каталог состояния можно заглянуть:
/// символическая ссылка, файл вместо каталога или неверные права запрещают это.
fn state_path_checks(path: &Path, root: bool) -> (Vec<Check>, bool) {
    let container_ok = match fs::symlink_metadata(path) {
        Ok(meta) => meta.is_dir() && !meta.file_type().is_symlink(),
        Err(error) => error.kind() == io::ErrorKind::NotFound,
    };
    let meta = match state_meta(path) {
        Ok(meta) => meta,
        Err(check) => return (vec![check], container_ok),
    };
    if meta.file_type().is_symlink() {
        return (
            vec![
                Check::new(
                    "state",
                    "state.directory",
                    "Каталог состояния",
                    CheckStatus::Fail,
                    format!(
                        "каталог состояния {} — символическая ссылка",
                        path.display()
                    ),
                )
                .with_hint("каталог состояния не должен быть ссылкой; укажите настоящий каталог"),
            ],
            false,
        );
    }
    if !meta.is_dir() {
        return (
            vec![Check::new(
                "state",
                "state.directory",
                "Каталог состояния",
                CheckStatus::Fail,
                format!("{} существует и не является каталогом", path.display()),
            )],
            false,
        );
    }
    let dir_check = private_dir_check(
        path,
        &meta,
        root,
        "state",
        "state.directory",
        "Каталог состояния",
    );
    if dir_check.status == CheckStatus::Fail {
        return (vec![dir_check], false);
    }
    if !root && meta.uid() == 0 {
        let mut checks = vec![dir_check];
        checks.extend(root_owned_state_checks());
        return (checks, true);
    }
    let mode = meta.permissions().mode() & 0o777;
    if mode & 0o500 != 0o500 {
        return (vec![dir_check], false);
    }
    let mut checks = vec![dir_check];
    checks.extend(subscriptions_check(path, root));
    checks.push(machine_id_check(path));
    (checks, true)
}

/// Содержимое каталога состояния, принадлежащего root, без root не проверить:
/// это предупреждение с подсказкой повторить диагностику через sudo.
fn root_owned_state_checks() -> Vec<Check> {
    vec![
        Check::new(
            "state",
            "state.subscriptions",
            "Каталог подписок",
            CheckStatus::Warn,
            "каталог состояния принадлежит root и закрыт; содержимое проверит sudo raycat doctor",
        )
        .with_hint("запустите через sudo: sudo raycat doctor"),
        Check::new(
            "state",
            "state.machine_id",
            "Файл machine-id",
            CheckStatus::Warn,
            "каталог состояния принадлежит root и закрыт; файл проверит sudo raycat doctor",
        )
        .with_hint("запустите через sudo: sudo raycat doctor"),
    ]
}

fn state_meta(path: &Path) -> Result<fs::Metadata, Check> {
    let title = "Каталог состояния";
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(meta),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Err(Check::new(
            "state",
            "state.directory",
            title,
            CheckStatus::Warn,
            format!("каталог {} ещё не создан", path.display()),
        )
        .with_hint("появится при первом запуске демона или задайте RAYCAT_STATE_DIR")),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => Err(Check::new(
            "state",
            "state.directory",
            title,
            CheckStatus::Fail,
            format!(
                "нет доступа к каталогу состояния {}: {error}",
                path.display()
            ),
        )
        .with_hint("запустите через sudo: sudo raycat doctor")),
        Err(error) => Err(Check::new(
            "state",
            "state.directory",
            title,
            CheckStatus::Fail,
            format!("не удалось проверить {}: {error}", path.display()),
        )),
    }
}

fn private_dir_check(
    path: &Path,
    meta: &fs::Metadata,
    root: bool,
    group: &'static str,
    name: &'static str,
    title: &'static str,
) -> Check {
    let mode = meta.permissions().mode() & 0o777;
    let uid = meta.uid();
    let current = paths::euid();
    if mode & 0o077 != 0 {
        return Check::new(
            group,
            name,
            title,
            CheckStatus::Fail,
            format!(
                "каталог {} доступен группе или остальным (права {mode:03o})",
                path.display()
            ),
        )
        .with_hint(format!("chmod 700 {}", path.display()));
    }
    if root && uid != 0 {
        return Check::new(
            group,
            name,
            title,
            CheckStatus::Fail,
            format!(
                "каталог {} принадлежит uid {uid}, а демон работает от root",
                path.display()
            ),
        )
        .with_hint(format!("chown -R 0:0 {}", path.display()));
    }
    if !root && uid != current && uid != 0 {
        return Check::new(
            group,
            name,
            title,
            CheckStatus::Fail,
            format!(
                "каталог {} принадлежит uid {uid}, а процесс работает от uid {current}",
                path.display()
            ),
        )
        .with_hint(format!("chown -R {current}: {}", path.display()));
    }
    if mode == 0o700 {
        Check::new(
            group,
            name,
            title,
            CheckStatus::Ok,
            format!("{}: права 700, владелец подходит", path.display()),
        )
    } else {
        Check::new(
            group,
            name,
            title,
            CheckStatus::Warn,
            format!(
                "каталог {} имеет права {mode:03o}; демон ограничит их до 700",
                path.display()
            ),
        )
        .with_hint(format!("chmod 700 {}", path.display()))
    }
}

fn subscriptions_check(state: &Path, root: bool) -> Vec<Check> {
    let path = state.join("subscriptions");
    let meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return vec![Check::new(
                "state",
                "state.subscriptions",
                "Каталог подписок",
                CheckStatus::Warn,
                "каталог подписок ещё не создан: его создаст демон при запуске",
            )];
        }
        Err(error) => {
            return vec![Check::new(
                "state",
                "state.subscriptions",
                "Каталог подписок",
                CheckStatus::Warn,
                format!("не удалось проверить {}: {error}", path.display()),
            )];
        }
    };
    if meta.file_type().is_symlink() {
        return vec![
            Check::new(
                "state",
                "state.subscriptions",
                "Каталог подписок",
                CheckStatus::Fail,
                format!("каталог {} — символическая ссылка", path.display()),
            )
            .with_hint("удалите ссылку: демон не принимает каталог подписок-ссылку"),
        ];
    }
    if !meta.is_dir() {
        return vec![Check::new(
            "state",
            "state.subscriptions",
            "Каталог подписок",
            CheckStatus::Fail,
            format!("{} не является каталогом", path.display()),
        )];
    }
    vec![private_dir_check(
        &path,
        &meta,
        root,
        "state",
        "state.subscriptions",
        "Каталог подписок",
    )]
}

/// Открывает обычный файл, не переходя по символической ссылке: между проверкой
/// метаданных и открытием путь подменить нельзя. `O_NONBLOCK` не даёт открытию FIFO
/// или устройства подвесить doctor до проверки типа.
fn open_regular_nofollow(path: &Path) -> io::Result<File> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} не является обычным файлом", path.display()),
        ));
    }
    Ok(file)
}

/// Читает не больше `max + 1` байт: по длине результата видно превышение лимита.
fn read_bounded(file: File, max: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(max.saturating_add(1)).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn machine_id_too_long(title: &'static str) -> Check {
    Check::new(
        "state",
        "state.machine_id",
        title,
        CheckStatus::Fail,
        "файл machine-id повреждён: он слишком длинный",
    )
    .with_hint("удалите файл machine-id: демон создаст новый идентификатор")
}

fn open_machine_id(path: &Path, title: &'static str) -> Result<(File, fs::Metadata), Check> {
    let file = match open_regular_nofollow(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(Check::new(
                "state",
                "state.machine_id",
                title,
                CheckStatus::Ok,
                "файла machine-id ещё нет: он создастся при первом запуске демона",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            return Err(Check::new(
                "state",
                "state.machine_id",
                title,
                CheckStatus::Warn,
                format!("нет доступа к файлу {}: {error}", path.display()),
            )
            .with_hint("запустите через sudo: sudo raycat doctor"));
        }
        Err(error)
            if error.kind() == io::ErrorKind::InvalidInput
                || error.raw_os_error() == Some(libc::ELOOP) =>
        {
            return Err(Check::new(
                "state",
                "state.machine_id",
                title,
                CheckStatus::Fail,
                format!("{} не является обычным файлом", path.display()),
            )
            .with_hint("удалите подозрительный файл machine-id: демон создаст новый"));
        }
        Err(error) => {
            return Err(Check::new(
                "state",
                "state.machine_id",
                title,
                CheckStatus::Warn,
                format!("не удалось проверить {}: {error}", path.display()),
            ));
        }
    };
    let meta = file.metadata().map_err(|error| {
        Check::new(
            "state",
            "state.machine_id",
            title,
            CheckStatus::Warn,
            format!("не удалось проверить {}: {error}", path.display()),
        )
    })?;
    Ok((file, meta))
}

fn machine_id_check(state: &Path) -> Check {
    let path = state.join("machine-id");
    let title = "Файл machine-id";
    let (file, meta) = match open_machine_id(&path, title) {
        Ok(opened) => opened,
        Err(check) => return check,
    };
    let mode = meta.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        return Check::new(
            "state",
            "state.machine_id",
            title,
            CheckStatus::Fail,
            format!(
                "файл {} доступен группе или остальным (права {mode:03o})",
                path.display()
            ),
        )
        .with_hint(format!("chmod 600 {}", path.display()));
    }
    if meta.len() > MAX_MACHINE_ID_FILE {
        return machine_id_too_long(title);
    }
    let bytes = match read_bounded(file, MAX_MACHINE_ID_FILE) {
        Ok(bytes) => bytes,
        Err(error) => {
            return Check::new(
                "state",
                "state.machine_id",
                title,
                CheckStatus::Warn,
                format!("не удалось прочитать {}: {error}", path.display()),
            );
        }
    };
    if u64::try_from(bytes.len()).is_ok_and(|len| len > MAX_MACHINE_ID_FILE) {
        return machine_id_too_long(title);
    }
    let text = String::from_utf8_lossy(&bytes);
    let value = text.trim();
    if value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Check::new(
            "state",
            "state.machine_id",
            title,
            CheckStatus::Ok,
            "файл machine-id корректен",
        )
    } else {
        Check::new(
            "state",
            "state.machine_id",
            title,
            CheckStatus::Fail,
            "файл machine-id повреждён: ожидается 32 шестнадцатеричных символа",
        )
        .with_hint("исправьте или удалите файл machine-id: демон создаст новый")
    }
}

fn daemon_checks(
    env: &Env,
    root: bool,
    config: Option<&Config>,
    probes: &dyn Probes,
) -> (Vec<Check>, bool) {
    let mut checks = Vec::new();
    let socket = match paths::client_socket(env, root) {
        Ok(socket) => socket,
        Err(error) => {
            checks.push(
                Check::new(
                    "daemon",
                    "daemon.status",
                    "Состояние демона",
                    CheckStatus::Fail,
                    format!("не удалось определить сокет API демона: {error}"),
                )
                .with_hint("задайте RAYCAT_SOCKET или RAYCAT_STATE_DIR"),
            );
            return (checks, false);
        }
    };
    match probes.daemon_status(&socket) {
        Ok(status) => {
            checks.extend(running_daemon_checks(&status, config));
            (checks, true)
        }
        Err(ClientError::NotRunning) => {
            checks.push(
                Check::new(
                    "daemon",
                    "daemon.status",
                    "Состояние демона",
                    CheckStatus::Warn,
                    format!("демон не запущен: сокет {} не найден", socket.display()),
                )
                .with_hint(
                    "запустите службу: sudo systemctl start raycat (в Docker: docker compose up -d raycat)",
                ),
            );
            (checks, false)
        }
        Err(ClientError::Denied) => {
            checks.push(
                Check::new(
                    "daemon",
                    "daemon.status",
                    "Состояние демона",
                    CheckStatus::Warn,
                    "нет доступа к демону: он запущен от root",
                )
                .with_hint("запустите: sudo raycat doctor"),
            );
            (checks, false)
        }
        Err(error) => {
            checks.push(
                Check::new(
                    "daemon",
                    "daemon.status",
                    "Состояние демона",
                    CheckStatus::Fail,
                    scrub(&error.to_string(), config),
                )
                .with_hint(
                    "проверьте журнал: journalctl -u raycat -n 50 (в Docker: docker logs raycat) и перезапустите службу",
                ),
            );
            (checks, false)
        }
    }
}

fn running_daemon_checks(status: &DaemonStatus, config: Option<&Config>) -> Vec<Check> {
    let mut checks = Vec::new();
    let mut status_ok = true;
    let mode_text = render::mode_name(status.mode);
    let mut message = format!(
        "демон отвечает: версия {}, режим {}, время работы {}",
        scrub(&status.version, config),
        mode_text,
        format_duration(Duration::from_secs(status.uptime_secs))
    );
    let mut mode_hint = None;
    if let Some(config) = config {
        let expected = match config.mode {
            Mode::Proxy { .. } => ApiMode::Proxy,
            Mode::Gateway { .. } => ApiMode::Gateway,
        };
        if expected != status.mode {
            status_ok = false;
            let _ = write!(
                message,
                "; но в настройках выбран режим {} — перезапустите службу",
                plan::describe_mode(config)
            );
            mode_hint = Some("перезапустите службу: sudo systemctl restart raycat");
        }
    }
    let mut status_check = Check::new(
        "daemon",
        "daemon.status",
        "Состояние демона",
        if status_ok {
            CheckStatus::Ok
        } else {
            CheckStatus::Warn
        },
        message,
    );
    if let Some(hint) = mode_hint {
        status_check = status_check.with_hint(hint);
    }
    checks.push(status_check);

    checks.push(xray_status_check(&status.xray, config));
    checks.push(tunnel_check(status, config));
    checks.push(subscriptions_status_check(&status.subscriptions, config));
    checks
}

fn xray_status_check(xray_status: &XrayStatus, config: Option<&Config>) -> Check {
    if !xray_status.running {
        return Check::new(
            "daemon",
            "daemon.xray",
            "Процесс xray",
            CheckStatus::Fail,
            "xray не запущен",
        )
        .with_hint(
            "проверьте журнал: journalctl -u raycat -n 50; перезапустите: sudo systemctl restart raycat",
        );
    }
    if xray_status.api_stuck {
        let silent = xray_status.api_silent_secs.unwrap_or_default();
        return Check::new(
            "daemon",
            "daemon.xray",
            "Процесс xray",
            CheckStatus::Fail,
            format!("xray запущен, но его API не отвечает уже {silent} с; демон перезапустит его"),
        )
        .with_hint("проверьте журнал: journalctl -u raycat -n 50 (в Docker: docker logs raycat)");
    }
    let mut details = Vec::new();
    if let Some(pid) = xray_status.pid {
        details.push(format!("pid {pid}"));
    }
    if xray_status.restarts > 0 {
        details.push(format!("перезапусков {}", xray_status.restarts));
    }
    let tail = if details.is_empty() {
        String::new()
    } else {
        format!(" ({})", details.join(", "))
    };
    let _ = config;
    Check::new(
        "daemon",
        "daemon.xray",
        "Процесс xray",
        CheckStatus::Ok,
        format!("xray работает{tail}"),
    )
}

fn tunnel_check(status: &DaemonStatus, config: Option<&Config>) -> Check {
    let tunnel = render::tunnel_text(status.tunnel, status.mode, status.kill_switch);
    let mut message = scrub(tunnel.headline, config);
    if let Some(hint) = tunnel.hint {
        message.push_str("; ");
        message.push_str(&scrub(hint, config));
    }
    if let Some(node) = &status.node {
        let _ = write!(message, "; текущий узел «{}»", scrub(&node.id, config));
    }
    let status_value = match status.tunnel {
        Tunnel::Working => CheckStatus::Ok,
        Tunnel::Checking => CheckStatus::Warn,
        Tunnel::NoLiveNodes | Tunnel::XrayDown | Tunnel::XrayStuck => CheckStatus::Fail,
    };
    let mut check = Check::new("daemon", "daemon.tunnel", "Туннель", status_value, message);
    if status_value != CheckStatus::Ok {
        check = check.with_hint(
            "проверьте журнал: journalctl -u raycat -n 50 (в Docker: docker logs raycat); список узлов: raycat nodes",
        );
    }
    check
}

fn subscriptions_status_check(
    subscriptions: &[SubscriptionStatus],
    config: Option<&Config>,
) -> Check {
    if subscriptions.is_empty() {
        return Check::new(
            "daemon",
            "daemon.subscriptions",
            "Подписки",
            CheckStatus::Warn,
            "демон не показывает подписок: возможно, они ещё не получены",
        )
        .with_hint("обновите подписки: sudo raycat update; состояние: raycat status");
    }
    let now = now_unix();
    let zone = local_zone();
    let mut failures = Vec::new();
    let mut warnings = Vec::new();
    for sub in subscriptions {
        let name = scrub(&sub.name, config);
        if let Some(note) = &sub.note {
            failures.push(format!("«{name}»: {}", scrub(note, config)));
        }
        if let Some(error) = &sub.last_error {
            failures.push(format!("«{name}»: ошибка: {}", scrub(error, config)));
        }
        match sub.expire {
            Some(expire) if expire > 0 && expire <= now => failures.push(format!(
                "«{name}»: срок подписки истёк {}",
                format_date(expire, zone)
            )),
            Some(expire) if expire > 0 && expire <= now.saturating_add(EXPIRY_WARN_SECS) => {
                warnings.push(format!(
                    "«{name}»: срок подписки истекает {}",
                    format_date(expire, zone)
                ));
            }
            _ => {}
        }
        if sub.nodes == 0 && sub.note.is_none() && sub.last_error.is_none() {
            warnings.push(format!("«{name}»: узлов нет"));
        }
    }
    if !failures.is_empty() {
        let mut text = failures.join("; ");
        if !warnings.is_empty() {
            text.push_str("; ");
            text.push_str(&warnings.join("; "));
        }
        return Check::new(
            "daemon",
            "daemon.subscriptions",
            "Подписки",
            CheckStatus::Fail,
            text,
        )
        .with_hint(
            "подробности: raycat status; проверить ответ провайдера: sudo raycat fetch <подписка>; обновить: sudo raycat update",
        );
    }
    if !warnings.is_empty() {
        return Check::new(
            "daemon",
            "daemon.subscriptions",
            "Подписки",
            CheckStatus::Warn,
            warnings.join("; "),
        )
        .with_hint("обновите подписки: sudo raycat update; состояние: raycat status");
    }
    Check::new(
        "daemon",
        "daemon.subscriptions",
        "Подписки",
        CheckStatus::Ok,
        format!("подписок {}, ошибок и просрочек нет", subscriptions.len()),
    )
}

fn xray_checks(config: Option<&Config>, state: Option<&Path>, probes: &dyn Probes) -> Vec<Check> {
    let Some(config) = config else {
        return vec![
            Check::new(
                "xray",
                "xray.binary",
                "Двоичный файл xray",
                CheckStatus::Warn,
                "не проверено: настройки не прочитаны",
            ),
            Check::new(
                "xray",
                "xray.config",
                "Кэшированный конфиг xray",
                CheckStatus::Warn,
                "не проверено: настройки не прочитаны",
            ),
        ];
    };
    let mut checks = Vec::new();
    let binary = probes.xray_binary(&config.xray.path);
    let binary_ok = binary.is_ok();
    match binary {
        Ok(()) => checks.push(Check::new(
            "xray",
            "xray.binary",
            "Двоичный файл xray",
            CheckStatus::Ok,
            format!("xray доступен: {}", config.xray.path.display()),
        )),
        Err(error) => checks.push(
            Check::new(
                "xray",
                "xray.binary",
                "Двоичный файл xray",
                CheckStatus::Fail,
                format!("xray недоступен: {}", scrub(&error, Some(config))),
            )
            .with_hint("проверьте xray.path в настройках или переустановите raycat"),
        ),
    }
    let Some(state) = state else {
        checks.push(Check::new(
            "xray",
            "xray.config",
            "Кэшированный конфиг xray",
            CheckStatus::Warn,
            "не проверен: каталог состояния не определён",
        ));
        return checks;
    };
    checks.push(cached_xray_check(
        &state.join("xray.json"),
        &config.xray.path,
        binary_ok,
        config,
        probes,
    ));
    checks
}

fn cached_xray_check(
    path: &Path,
    bin: &Path,
    binary_ok: bool,
    config: &Config,
    probes: &dyn Probes,
) -> Check {
    let meta = match cached_xray_meta(path) {
        Ok(meta) => meta,
        Err(check) => return check,
    };
    let mode = meta.permissions().mode() & 0o777;
    let mode_problem = (mode & 0o077 != 0).then(|| {
        sanitize(&format!(
            "файл {} доступен группе или остальным (права {mode:03o})",
            path.display()
        ))
    });
    if let Err(mut check) = read_cached_xray(path, config) {
        if let Some(problem) = mode_problem {
            check.message = sanitize(&format!("{problem}; {}", check.message));
        }
        return check;
    }
    if !binary_ok {
        if let Some(problem) = mode_problem {
            return Check::new(
                "xray",
                "xray.config",
                "Кэшированный конфиг xray",
                CheckStatus::Fail,
                format!("{problem}; xray недоступен, проверка run -test пропущена"),
            )
            .with_hint(format!("chmod 600 {}", path.display()));
        }
        return Check::new(
            "xray",
            "xray.config",
            "Кэшированный конфиг xray",
            CheckStatus::Warn,
            "кэшированный конфиг xray — корректный JSON, но xray недоступен: проверка run -test пропущена",
        );
    }
    match probes.xray_config(bin, path) {
        Ok(()) => match mode_problem {
            Some(problem) => Check::new(
                "xray",
                "xray.config",
                "Кэшированный конфиг xray",
                CheckStatus::Fail,
                problem,
            )
            .with_hint(format!("chmod 600 {}", path.display())),
            None => Check::new(
                "xray",
                "xray.config",
                "Кэшированный конфиг xray",
                CheckStatus::Ok,
                "кэшированный конфиг xray принят xray run -test",
            ),
        },
        Err(error) => {
            let safe_error = scrub(&error, Some(config));
            let launch_failure = error.starts_with("не удалось запустить xray");
            let mut message = if launch_failure {
                format!("не удалось проверить конфиг через xray: {safe_error}")
            } else {
                format!("кэшированный конфиг xray не прошёл проверку: {safe_error}")
            };
            if let Some(problem) = mode_problem {
                message = format!("{problem}; {message}");
            }
            let hint = if launch_failure {
                "проверьте xray.path и права на запуск xray; затем перезапустите службу"
            } else {
                "пересоберите конфиг: sudo raycat check; затем перезапустите службу"
            };
            Check::new(
                "xray",
                "xray.config",
                "Кэшированный конфиг xray",
                CheckStatus::Fail,
                message,
            )
            .with_hint(hint)
        }
    }
}

fn cached_xray_meta(path: &Path) -> Result<fs::Metadata, Check> {
    let title = "Кэшированный конфиг xray";
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(Check::new(
                "xray",
                "xray.config",
                title,
                CheckStatus::Warn,
                "кэшированный конфиг xray не найден: демон ещё не собирал конфиг",
            )
            .with_hint(
                "запустите службу: sudo systemctl start raycat; проверить сборку: sudo raycat check",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            return Err(Check::new(
                "xray",
                "xray.config",
                title,
                CheckStatus::Warn,
                format!("нет доступа к {}: {error}", path.display()),
            )
            .with_hint("запустите через sudo: sudo raycat doctor"));
        }
        Err(error) => {
            return Err(Check::new(
                "xray",
                "xray.config",
                title,
                CheckStatus::Warn,
                format!("не удалось проверить {}: {error}", path.display()),
            ));
        }
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(Check::new(
            "xray",
            "xray.config",
            title,
            CheckStatus::Fail,
            format!("{} не является обычным файлом", path.display()),
        )
        .with_hint("удалите подозрительный файл конфига и перезапустите службу"));
    }
    Ok(meta)
}

fn read_cached_xray(path: &Path, config: &Config) -> Result<(), Check> {
    let title = "Кэшированный конфиг xray";
    let read_error = |error: &io::Error| {
        Check::new(
            "xray",
            "xray.config",
            title,
            CheckStatus::Fail,
            scrub(
                &format!("не удалось прочитать {}: {error}", path.display()),
                Some(config),
            ),
        )
    };
    let file = open_regular_nofollow(path).map_err(|error| read_error(&error))?;
    let bytes = read_bounded(file, MAX_CACHED_XRAY).map_err(|error| read_error(&error))?;
    if u64::try_from(bytes.len()).is_ok_and(|len| len > MAX_CACHED_XRAY) {
        return Err(Check::new(
            "xray",
            "xray.config",
            title,
            CheckStatus::Fail,
            "кэшированный конфиг xray слишком большой",
        ));
    }
    if serde_json::from_slice::<serde_json::Value>(&bytes).is_err() {
        return Err(Check::new(
            "xray",
            "xray.config",
            title,
            CheckStatus::Fail,
            "кэшированный конфиг xray повреждён: это не JSON",
        )
        .with_hint("пересоберите конфиг: sudo raycat check; затем перезапустите службу"));
    }
    Ok(())
}

fn gateway_checks(
    config: Option<&Config>,
    daemon_running: bool,
    probes: &dyn Probes,
) -> Vec<Check> {
    let Some(config) = config else {
        return vec![
            Check::new(
                "gateway",
                "gateway.rules",
                "Правила перехвата",
                CheckStatus::Warn,
                "не проверено: настройки не прочитаны",
            ),
            Check::new(
                "gateway",
                "gateway.dns",
                "Утечка DNS Docker",
                CheckStatus::Warn,
                "не проверено: настройки не прочитаны",
            ),
        ];
    };
    if matches!(config.mode, Mode::Proxy { .. }) {
        return vec![Check::new(
            "gateway",
            "gateway.rules",
            "Правила перехвата",
            CheckStatus::Ok,
            "режим прокси: правила перехвата не нужны",
        )];
    }
    vec![
        gateway_rules_check(config, daemon_running, probes),
        gateway_dns_check(config, probes),
    ]
}

fn gateway_rules_check(config: &Config, daemon_running: bool, probes: &dyn Probes) -> Check {
    let title = "Правила перехвата";
    let rules = plan::gateway_rules_until(config, Instant::now() + GATEWAY_PROBE_TIMEOUT);
    match rules {
        Ok(Some(rules)) => {
            if probes.rules_installed(&rules) {
                Check::new(
                    "gateway",
                    "gateway.rules",
                    title,
                    CheckStatus::Ok,
                    "правила перехвата установлены",
                )
            } else if daemon_running {
                Check::new(
                    "gateway",
                    "gateway.rules",
                    title,
                    CheckStatus::Fail,
                    "правила перехвата не установлены, хотя демон запущен",
                )
                .with_hint(
                    "проверьте журнал: journalctl -u raycat -n 50; перезапустите: sudo systemctl restart raycat",
                )
            } else {
                Check::new(
                    "gateway",
                    "gateway.rules",
                    title,
                    CheckStatus::Warn,
                    "правила перехвата не установлены: демон не запущен или недоступен",
                )
                .with_hint(
                    "запустите службу: sudo systemctl start raycat; проверить правила: sudo raycat check",
                )
            }
        }
        Ok(None) => Check::new(
            "gateway",
            "gateway.rules",
            title,
            CheckStatus::Fail,
            "режим шлюза, но правила перехвата не определены",
        ),
        Err(error) => Check::new(
            "gateway",
            "gateway.rules",
            title,
            CheckStatus::Fail,
            scrub(
                &format!("не удалось определить правила перехвата: {error:#}"),
                Some(config),
            ),
        )
        .with_hint("проверьте mode, lan_interface и lan_subnets; нужны iproute2 и nftables"),
    }
}

fn gateway_dns_check(config: &Config, probes: &dyn Probes) -> Check {
    match probes.dns_leak() {
        Some(message) => Check::new(
            "gateway",
            "gateway.dns",
            "Утечка DNS Docker",
            CheckStatus::Fail,
            scrub(&format!("обнаружена утечка DNS: {message}"), Some(config)),
        ),
        None => Check::new(
            "gateway",
            "gateway.dns",
            "Утечка DNS Docker",
            CheckStatus::Ok,
            "утечки DNS Docker не обнаружено",
        ),
    }
}

fn tuning_checks(config: Option<&Config>, probes: &dyn Probes) -> Vec<Check> {
    let mut checks = Vec::new();
    if let Some(config) = config {
        let decision = probes.congestion(&config.xray.tcp_congestion);
        match decision {
            CongestionDecision::Off => checks.push(Check::new(
                "tuning",
                "tuning.congestion",
                "Управление перегрузкой TCP",
                CheckStatus::Ok,
                "выключено (tcp_congestion = off)",
            )),
            CongestionDecision::Use(name) => checks.push(Check::new(
                "tuning",
                "tuning.congestion",
                "Управление перегрузкой TCP",
                CheckStatus::Ok,
                format!("включено: {name}"),
            )),
            CongestionDecision::Skipped(reason) => checks.push(Check::new(
                "tuning",
                "tuning.congestion",
                "Управление перегрузкой TCP",
                CheckStatus::Warn,
                format!("не включено: {}", sanitize(&reason)),
            )),
        }
    } else {
        checks.push(Check::new(
            "tuning",
            "tuning.congestion",
            "Управление перегрузкой TCP",
            CheckStatus::Warn,
            "не проверено: настройки не прочитаны",
        ));
    }
    match probes.udp_buffers() {
        Some(message) => checks.push(Check::new(
            "tuning",
            "tuning.udp_buffers",
            "Буферы UDP",
            CheckStatus::Warn,
            sanitize(&message),
        )),
        None => checks.push(Check::new(
            "tuning",
            "tuning.udp_buffers",
            "Буферы UDP",
            CheckStatus::Ok,
            "буферы UDP не вызывают предупреждений",
        )),
    }
    checks
}

/// Собирает отчёт по всем группам, не прерываясь на ошибке настроек.
pub(crate) fn collect(file: Option<&Path>, env: &Env, root: bool, probes: &dyn Probes) -> Report {
    let (mut checks, config) = config_checks(file, env, root);
    let (state, state_path) = state_checks(env, root);
    checks.extend(state);
    let (daemon, daemon_running) = daemon_checks(env, root, config.as_ref(), probes);
    checks.extend(daemon);
    checks.extend(xray_checks(config.as_ref(), state_path.as_deref(), probes));
    checks.extend(gateway_checks(config.as_ref(), daemon_running, probes));
    checks.extend(tuning_checks(config.as_ref(), probes));
    Report::new(checks)
}

pub(crate) fn render_json(report: &Report) -> Result<String> {
    serde_json::to_string_pretty(report).context("не удалось собрать JSON")
}

pub(crate) fn render_human(report: &Report) -> String {
    let mut lines = Vec::new();
    let headline = match (report.failures, report.warnings) {
        (0, 0) => "raycat doctor: всё в порядке".to_owned(),
        (0, warnings) => format!("raycat doctor: предупреждений {warnings}"),
        (failures, 0) => format!("raycat doctor: ошибок {failures}"),
        (failures, warnings) => {
            format!("raycat doctor: ошибок {failures}, предупреждений {warnings}")
        }
    };
    lines.push(headline);
    for (group, title) in GROUPS {
        let selected: Vec<&Check> = report
            .checks
            .iter()
            .filter(|check| check.group == group)
            .collect();
        if selected.is_empty() {
            continue;
        }
        lines.push(String::new());
        lines.push(title.to_owned());
        for check in selected {
            let message = check.message.replace('\n', "\n      ");
            lines.push(format!(
                "  [{}] {}: {message}",
                check.status.label(),
                check.title
            ));
            if let Some(hint) = &check.hint {
                lines.push(format!(
                    "      подсказка: {}",
                    hint.replace('\n', "\n      ")
                ));
            }
        }
    }
    lines.push(String::new());
    lines.push(format!(
        "Итог: ошибок {}, предупреждений {}",
        report.failures, report.warnings
    ));
    lines.join("\n")
}

pub(crate) fn run(sub: &ArgMatches, env: &Env) -> Result<bool> {
    let file = paths::config_file(
        cli::config_path(sub).map(PathBuf::as_path),
        env,
        Path::exists,
    );
    let report = collect(file.as_deref(), env, paths::is_root(), &SystemProbes);
    let output = if sub.get_flag("json") {
        render_json(&report)?
    } else {
        render_human(&report)
    };
    let _ = writeln!(io::stdout().lock(), "{output}");
    Ok(report.failures == 0)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use raycat_proto::{CurrentNode, SubscriptionStatus};
    use serde_json::Value;

    use super::*;
    use crate::testing::TempDir;

    const SECRET_URL: &str = "https://panel.example.com/sub/secretToken1234?token=topsecret";

    struct FakeProbes {
        status: FakeStatus,
        binary: Result<(), String>,
        xray_test: Result<(), String>,
        installed: bool,
        dns_leak: Option<String>,
        congestion: CongestionDecision,
        udp: Option<String>,
    }

    enum FakeStatus {
        Running(Box<DaemonStatus>),
        NotRunning,
        Denied,
        TimedOut,
    }

    impl FakeStatus {
        fn clone_status(&self) -> Self {
            match self {
                Self::Running(status) => Self::Running(status.clone()),
                Self::NotRunning => Self::NotRunning,
                Self::Denied => Self::Denied,
                Self::TimedOut => Self::TimedOut,
            }
        }
    }

    impl Default for FakeProbes {
        fn default() -> Self {
            Self {
                status: FakeStatus::Running(Box::new(daemon_status())),
                binary: Ok(()),
                xray_test: Ok(()),
                installed: true,
                dns_leak: None,
                congestion: CongestionDecision::Use("bbr".to_owned()),
                udp: None,
            }
        }
    }

    impl Probes for FakeProbes {
        fn daemon_status(&self, _socket: &Path) -> Result<DaemonStatus, ClientError> {
            match &self.status {
                FakeStatus::Running(status) => Ok((**status).clone()),
                FakeStatus::NotRunning => Err(ClientError::NotRunning),
                FakeStatus::Denied => Err(ClientError::Denied),
                FakeStatus::TimedOut => Err(ClientError::TimedOut),
            }
        }

        fn xray_binary(&self, _path: &Path) -> Result<(), String> {
            self.binary.clone()
        }

        fn xray_config(&self, _bin: &Path, _config: &Path) -> Result<(), String> {
            self.xray_test.clone()
        }

        fn rules_installed(&self, _rules: &Rules) -> bool {
            self.installed
        }

        fn dns_leak(&self) -> Option<String> {
            self.dns_leak.clone()
        }

        fn congestion(&self, _setting: &TcpCongestion) -> CongestionDecision {
            self.congestion.clone()
        }

        fn udp_buffers(&self) -> Option<String> {
            self.udp.clone()
        }
    }

    fn daemon_status() -> DaemonStatus {
        DaemonStatus {
            version: "0.1.0".to_owned(),
            mode: ApiMode::Proxy,
            uptime_secs: 120,
            kill_switch: None,
            xray: XrayStatus {
                running: true,
                pid: Some(42),
                restarts: 0,
                api_silent_secs: None,
                api_stuck: false,
            },
            tunnel: Tunnel::Working,
            node: Some(CurrentNode {
                id: "main/NL-1".to_owned(),
                subscription: "main".to_owned(),
                name: "NL-1".to_owned(),
                latency_ms: Some(20),
                pinned: false,
                reason: None,
            }),
            subscriptions: vec![SubscriptionStatus {
                name: "main".to_owned(),
                url: "https://panel.example.com/…1234".to_owned(),
                title: Some("Провайдер".to_owned()),
                used_bytes: None,
                total_bytes: None,
                expire: None,
                nodes: 2,
                updated_at: Some(1_700_000_000),
                next_update: None,
                last_error: None,
                updating: false,
                app: "happ".to_owned(),
                platform: "windows".to_owned(),
                update_interval_secs: None,
                cut: 0,
                note: None,
                announce: None,
            }],
        }
    }

    fn config_text(extra: &str) -> String {
        format!(
            "[[subscription]]\nname = \"main\"\nurl = \"{SECRET_URL}\"\napp = \"happ\"\nplatform = \"windows\"\n{extra}"
        )
    }

    fn write_private(path: &Path, text: &str) {
        fs::write(path, text).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    struct Fixture {
        temp: TempDir,
        config: PathBuf,
        state: PathBuf,
        env: Env,
    }

    impl Fixture {
        fn new(label: &str, extra: &str) -> Self {
            let temp = TempDir::new(label);
            let config = temp.path().join("config.toml");
            write_private(&config, &config_text(extra));
            let state = temp.path().join("state");
            fs::create_dir(&state).unwrap();
            fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
            let subscriptions = state.join("subscriptions");
            fs::create_dir(&subscriptions).unwrap();
            fs::set_permissions(&subscriptions, fs::Permissions::from_mode(0o700)).unwrap();
            write_private(&state.join("machine-id"), &format!("{}\n", "a".repeat(32)));
            write_private(&state.join("xray.json"), "{}");
            let env: Env = [("RAYCAT_STATE_DIR".to_owned(), state.display().to_string())]
                .into_iter()
                .collect();
            Self {
                temp,
                config,
                state,
                env,
            }
        }

        fn collect(&self, probes: &FakeProbes) -> Report {
            collect(Some(&self.config), &self.env, false, probes)
        }
    }

    fn check<'a>(report: &'a Report, name: &str) -> &'a Check {
        report
            .checks
            .iter()
            .find(|check| check.name == name)
            .unwrap_or_else(|| panic!("нет проверки {name}: {:?}", report.checks))
    }

    #[test]
    fn a_healthy_setup_has_no_failures_or_warnings() {
        let fixture = Fixture::new("doctor-healthy", "");
        let report = fixture.collect(&FakeProbes::default());
        assert!(report.ok);
        assert_eq!((report.failures, report.warnings), (0, 0), "{report:#?}");
        for name in [
            "config.load",
            "config.permissions",
            "config.warnings",
            "state.directory",
            "state.subscriptions",
            "state.machine_id",
            "daemon.status",
            "daemon.xray",
            "daemon.tunnel",
            "daemon.subscriptions",
            "xray.binary",
            "xray.config",
            "gateway.rules",
            "tuning.congestion",
            "tuning.udp_buffers",
        ] {
            assert_eq!(check(&report, name).status, CheckStatus::Ok, "{name}");
        }
        let human = render_human(&report);
        assert!(human.contains("Настройки"), "{human}");
        assert!(human.contains("Каталог состояния"), "{human}");
        assert!(human.contains("Демон"), "{human}");
        assert!(
            human.contains("Итог: ошибок 0, предупреждений 0"),
            "{human}"
        );
        assert!(
            human.contains("режим прокси: правила перехвата не нужны"),
            "{human}"
        );
        assert!(!human.contains(SECRET_URL), "{human}");
        assert!(!human.contains("secretToken1234"), "{human}");

        let json: Value = serde_json::from_str(&render_json(&report).unwrap()).unwrap();
        assert_eq!(json["ok"], true);
        assert_eq!(json["failures"], 0);
        assert_eq!(json["warnings"], 0);
        assert!(
            json["checks"]
                .as_array()
                .is_some_and(|items| !items.is_empty())
        );
        for item in json["checks"].as_array().unwrap() {
            for key in ["group", "name", "title", "status", "message"] {
                assert!(item.get(key).is_some(), "нет ключа {key}: {item}");
            }
            let status = item["status"].as_str().unwrap();
            assert!(matches!(status, "ok" | "warn" | "fail"), "{status}");
        }
        let text = render_json(&report).unwrap();
        assert!(!text.contains("secretToken1234"), "{text}");
        assert!(!text.contains("topsecret"), "{text}");
    }

    #[test]
    fn a_broken_config_fails_but_state_and_daemon_are_still_checked() {
        let temp = TempDir::new("doctor-broken-config");
        let config = temp.path().join("config.toml");
        write_private(
            &config,
            &format!("[[subscription]\nurl = \"{SECRET_URL}\"\n"),
        );
        let state = temp.path().join("state");
        fs::create_dir(&state).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        let env: Env = [("RAYCAT_STATE_DIR".to_owned(), state.display().to_string())]
            .into_iter()
            .collect();
        let probes = FakeProbes {
            status: FakeStatus::NotRunning,
            ..FakeProbes::default()
        };
        let report = collect(Some(&config), &env, false, &probes);
        assert!(!report.ok);
        assert_eq!(check(&report, "config.load").status, CheckStatus::Fail);
        assert!(report.checks.iter().any(|check| check.group == "state"));
        assert!(
            report
                .checks
                .iter()
                .any(|check| check.name == "daemon.status")
        );
        assert_eq!(check(&report, "daemon.status").status, CheckStatus::Warn);
        assert!(
            report
                .checks
                .iter()
                .any(|check| check.name == "gateway.rules")
        );
        let text = format!(
            "{}\n{}",
            render_human(&report),
            render_json(&report).unwrap()
        );
        assert!(!text.contains("secretToken1234"), "{text}");
        assert!(!text.contains("topsecret"), "{text}");
        assert!(!text.contains(SECRET_URL), "{text}");
    }

    #[test]
    fn config_permissions_and_warnings_are_reported() {
        let fixture = Fixture::new(
            "doctor-permissions",
            "[mode]\ntype = \"proxy\"\nlisten = \"127.0.0.1:7890\"\nkill_switch = true\n",
        );
        fs::set_permissions(&fixture.config, fs::Permissions::from_mode(0o644)).unwrap();
        let report = fixture.collect(&FakeProbes::default());
        assert_eq!(check(&report, "config.load").status, CheckStatus::Ok);
        let permissions = check(&report, "config.permissions");
        assert_eq!(permissions.status, CheckStatus::Fail);
        assert!(
            permissions.message.contains("chmod 600")
                || permissions
                    .hint
                    .as_deref()
                    .is_some_and(|hint| hint.contains("chmod 600"))
        );
        let warnings = check(&report, "config.warnings");
        assert_eq!(warnings.status, CheckStatus::Warn);
        assert!(warnings.message.contains("kill_switch"), "{warnings:?}");
        assert!(!report.ok);
    }

    #[test]
    fn state_symlinks_modes_and_corrupt_machine_id_fail() {
        let fixture = Fixture::new("doctor-state", "");
        fs::write(fixture.state.join("machine-id"), "not-an-id").unwrap();
        let report = fixture.collect(&FakeProbes::default());
        assert_eq!(check(&report, "state.machine_id").status, CheckStatus::Fail);

        fs::set_permissions(&fixture.state, fs::Permissions::from_mode(0o755)).unwrap();
        let report = fixture.collect(&FakeProbes::default());
        let directory = check(&report, "state.directory");
        assert_eq!(directory.status, CheckStatus::Fail);
        assert!(
            directory.message.contains("755")
                || directory
                    .hint
                    .as_deref()
                    .is_some_and(|hint| hint.contains("chmod 700"))
        );

        let real = fixture.temp.path().join("real-state");
        fs::create_dir(&real).unwrap();
        let link = fixture.temp.path().join("link-state");
        symlink(&real, &link).unwrap();
        let env: Env = [("RAYCAT_STATE_DIR".to_owned(), link.display().to_string())]
            .into_iter()
            .collect();
        let report = collect(Some(&fixture.config), &env, false, &FakeProbes::default());
        let directory = check(&report, "state.directory");
        assert_eq!(directory.status, CheckStatus::Fail);
        assert!(
            directory.message.contains("символическая ссылка"),
            "{directory:?}"
        );
        let cached = check(&report, "xray.config");
        assert_eq!(cached.status, CheckStatus::Warn);
        assert!(
            cached.message.contains("каталог состояния не определён"),
            "{cached:?}"
        );
    }

    #[test]
    fn a_user_xray_file_must_exist_be_regular_and_executable() {
        let temp = TempDir::new("doctor-user-xray");
        let missing = temp.path().join("missing");
        assert!(user_xray_binary(&missing).is_err());
        let plain = temp.path().join("xray");
        fs::write(&plain, "#!/bin/sh\n").unwrap();
        let error = user_xray_binary(&plain).unwrap_err();
        assert!(error.contains("не исполняется"), "{error}");
        fs::set_permissions(&plain, fs::Permissions::from_mode(0o010)).unwrap();
        if !paths::is_root() {
            let error = user_xray_binary(&plain).unwrap_err();
            assert!(error.contains("не исполняется"), "{error}");
        }
        fs::set_permissions(&plain, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(user_xray_binary(&plain).is_ok());
        let dir = temp.path().join("dir");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(user_xray_binary(&dir).is_err());
    }

    #[test]
    fn symlinked_config_fails_only_for_root() {
        let fixture = Fixture::new("doctor-symlink-config", "");
        let link = fixture.temp.path().join("link.toml");
        symlink(&fixture.config, &link).unwrap();

        let report = collect(Some(&link), &fixture.env, false, &FakeProbes::default());
        assert_eq!(check(&report, "config.load").status, CheckStatus::Ok);
        let permissions = check(&report, "config.permissions");
        assert_eq!(permissions.status, CheckStatus::Ok, "{permissions:?}");
        assert!(
            permissions.message.contains("символическая ссылка"),
            "{permissions:?}"
        );

        let report = collect(Some(&link), &fixture.env, true, &FakeProbes::default());
        let permissions = check(&report, "config.permissions");
        assert_eq!(permissions.status, CheckStatus::Fail);
        assert!(
            permissions.message.contains("символическая ссылка"),
            "{permissions:?}"
        );
    }

    #[test]
    fn read_only_state_mode_is_warned_but_contents_are_inspected() {
        let fixture = Fixture::new("doctor-state-0500", "");
        fs::write(fixture.state.join("machine-id"), "not-an-id").unwrap();
        fs::set_permissions(&fixture.state, fs::Permissions::from_mode(0o500)).unwrap();
        let report = fixture.collect(&FakeProbes::default());
        let directory = check(&report, "state.directory");
        assert_eq!(directory.status, CheckStatus::Warn, "{directory:?}");
        assert_eq!(
            check(&report, "state.subscriptions").status,
            CheckStatus::Ok
        );
        assert_eq!(check(&report, "state.machine_id").status, CheckStatus::Fail);
        fs::set_permissions(&fixture.state, fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn root_owned_state_contents_are_warnings_with_sudo_hint() {
        let checks = root_owned_state_checks();
        assert_eq!(checks.len(), 2);
        for check in checks {
            assert_eq!(check.status, CheckStatus::Warn, "{check:?}");
            assert!(
                check
                    .hint
                    .as_deref()
                    .is_some_and(|hint| hint.contains("sudo raycat doctor")),
                "{check:?}"
            );
        }
    }

    #[test]
    fn xray_launch_failure_differs_from_config_rejection() {
        let fixture = Fixture::new("doctor-xray-launch", "");
        let launch = FakeProbes {
            xray_test: Err(
                "не удалось запустить xray: проверьте путь и права на запуск".to_owned(),
            ),
            ..FakeProbes::default()
        };
        let report = fixture.collect(&launch);
        let launch_check = check(&report, "xray.config");
        assert_eq!(launch_check.status, CheckStatus::Fail);
        assert!(
            launch_check
                .message
                .contains("не удалось проверить конфиг через xray"),
            "{launch_check:?}"
        );
        assert!(
            launch_check
                .hint
                .as_deref()
                .is_some_and(|hint| hint.contains("права на запуск")),
            "{launch_check:?}"
        );

        let rejected = FakeProbes {
            xray_test: Err("xray run -test отклонил кэшированный конфиг".to_owned()),
            ..FakeProbes::default()
        };
        let report = fixture.collect(&rejected);
        let rejected_check = check(&report, "xray.config");
        assert!(
            rejected_check.message.contains("не прошёл проверку"),
            "{rejected_check:?}"
        );
        assert!(
            rejected_check
                .hint
                .as_deref()
                .is_some_and(|hint| hint.contains("пересоберите конфиг")),
            "{rejected_check:?}"
        );
    }

    #[test]
    fn scrub_masks_uppercase_links_and_control_sequences() {
        let text = scrub(
            "ошибка HTTPS://panel.example.com/sub/SECRET\nLEAK\u{1b}[31mMORE",
            None,
        );
        assert!(!text.contains("SECRET"), "{text}");
        assert!(!text.contains("LEAK"), "{text}");
        assert!(text.contains("<ссылка скрыта>"), "{text}");
        assert!(!text.chars().any(char::is_control), "{text}");
    }

    #[test]
    fn doctor_never_creates_missing_state_directories_or_machine_id() {
        let temp = TempDir::new("doctor-no-side-effects");
        let config = temp.path().join("config.toml");
        write_private(&config, &config_text(""));
        let state = temp.path().join("absent/state");
        let env: Env = [("RAYCAT_STATE_DIR".to_owned(), state.display().to_string())]
            .into_iter()
            .collect();
        let probes = FakeProbes {
            status: FakeStatus::NotRunning,
            ..FakeProbes::default()
        };
        let report = collect(Some(&config), &env, false, &probes);
        assert_eq!(check(&report, "state.directory").status, CheckStatus::Warn);
        assert_eq!(check(&report, "daemon.status").status, CheckStatus::Warn);
        assert!(!state.exists());
        assert!(!temp.path().join("absent").exists());
        assert!(report.warnings >= 2);
        assert!(!report.ok || report.failures == 0);
        assert!(
            report.ok,
            "warning-only report should not fail: {report:#?}"
        );
    }

    #[test]
    fn daemon_not_running_and_denied_are_clear_warnings() {
        let fixture = Fixture::new("doctor-daemon", "");
        let not_running = FakeProbes {
            status: FakeStatus::NotRunning,
            ..FakeProbes::default()
        };
        let report = fixture.collect(&not_running);
        let daemon = check(&report, "daemon.status");
        assert_eq!(daemon.status, CheckStatus::Warn);
        assert!(daemon.message.contains("не запущен"), "{daemon:?}");
        assert!(
            daemon
                .hint
                .as_deref()
                .is_some_and(|hint| hint.contains("systemctl start"))
        );
        assert!(report.ok);

        let denied = FakeProbes {
            status: FakeStatus::Denied,
            ..FakeProbes::default()
        };
        let report = fixture.collect(&denied);
        let daemon = check(&report, "daemon.status");
        assert_eq!(daemon.status, CheckStatus::Warn);
        assert!(daemon.message.contains("root"), "{daemon:?}");
        assert!(
            daemon
                .hint
                .as_deref()
                .is_some_and(|hint| hint.contains("sudo raycat doctor"))
        );
        assert!(report.ok);

        let timed_out = FakeProbes {
            status: FakeStatus::TimedOut,
            ..FakeProbes::default()
        };
        let report = fixture.collect(&timed_out);
        assert_eq!(check(&report, "daemon.status").status, CheckStatus::Fail);
        assert!(!report.ok);
    }

    #[test]
    fn daemon_health_and_subscription_problems_are_reported_without_secrets() {
        let fixture = Fixture::new("doctor-daemon-bad", "");
        let mut status = daemon_status();
        status.xray.api_stuck = true;
        status.xray.api_silent_secs = Some(95);
        status.tunnel = Tunnel::XrayStuck;
        status.subscriptions = vec![
            SubscriptionStatus {
                name: "main".to_owned(),
                url: "https://panel.example.com/…1234".to_owned(),
                title: None,
                used_bytes: None,
                total_bytes: None,
                expire: None,
                nodes: 0,
                updated_at: None,
                next_update: None,
                last_error: Some(format!("ошибка запроса к {SECRET_URL}")),
                updating: false,
                app: "happ".to_owned(),
                platform: "windows".to_owned(),
                update_interval_secs: None,
                cut: 0,
                note: Some("истекла 01.01.2026".to_owned()),
                announce: None,
            },
            SubscriptionStatus {
                name: "backup".to_owned(),
                url: "https://b.example.com/…5678".to_owned(),
                title: None,
                used_bytes: None,
                total_bytes: None,
                expire: Some(now_unix().saturating_sub(10)),
                nodes: 0,
                updated_at: None,
                next_update: None,
                last_error: None,
                updating: false,
                app: "happ".to_owned(),
                platform: "windows".to_owned(),
                update_interval_secs: None,
                cut: 0,
                note: None,
                announce: None,
            },
        ];
        status.node = None;
        let probes = FakeProbes {
            status: FakeStatus::Running(Box::new(status)),
            ..FakeProbes::default()
        };
        let report = fixture.collect(&probes);
        assert_eq!(check(&report, "daemon.xray").status, CheckStatus::Fail);
        assert_eq!(check(&report, "daemon.tunnel").status, CheckStatus::Fail);
        let subs = check(&report, "daemon.subscriptions");
        assert_eq!(subs.status, CheckStatus::Fail);
        assert!(subs.message.contains("main"), "{subs:?}");
        assert!(subs.message.contains("backup"), "{subs:?}");
        assert!(subs.message.contains("истекла"), "{subs:?}");
        assert!(!report.ok);
        let text = format!(
            "{}\n{}",
            render_human(&report),
            render_json(&report).unwrap()
        );
        assert!(!text.contains("secretToken1234"), "{text}");
        assert!(!text.contains("topsecret"), "{text}");
        assert!(!text.contains(SECRET_URL), "{text}");
        assert!(!text.contains("panel.example.com/sub/secret"), "{text}");
    }

    #[test]
    fn gateway_checks_rules_and_dns_leak_only_for_gateway_mode() {
        let gateway = Fixture::new(
            "doctor-gateway",
            "[mode]\ntype = \"gateway\"\nkill_switch = true\n",
        );
        let mut status = daemon_status();
        status.mode = ApiMode::Gateway;
        status.kill_switch = Some(true);
        let failing = FakeProbes {
            status: FakeStatus::Running(Box::new(status)),
            installed: false,
            dns_leak: Some("DNS идёт через 192.168.0.1; задайте dns: [1.1.1.1]".to_owned()),
            ..FakeProbes::default()
        };
        let report = gateway.collect(&failing);
        assert_eq!(check(&report, "gateway.rules").status, CheckStatus::Fail);
        assert_eq!(check(&report, "gateway.dns").status, CheckStatus::Fail);
        assert!(check(&report, "gateway.dns").message.contains("1.1.1.1"));

        let healthy = FakeProbes {
            status: failing.status.clone_status(),
            installed: true,
            dns_leak: None,
            ..FakeProbes::default()
        };
        let report = gateway.collect(&healthy);
        assert_eq!(check(&report, "gateway.rules").status, CheckStatus::Ok);
        assert_eq!(check(&report, "gateway.dns").status, CheckStatus::Ok);
        assert!(report.ok, "{report:#?}");

        // Если демон не запущен, отсутствие правил — предупреждение, а не ошибка.
        let stopped = FakeProbes {
            status: FakeStatus::NotRunning,
            installed: false,
            ..FakeProbes::default()
        };
        let report = gateway.collect(&stopped);
        assert_eq!(check(&report, "gateway.rules").status, CheckStatus::Warn);
        assert!(report.ok, "{report:#?}");

        let proxy = Fixture::new("doctor-proxy-rules", "");
        let report = proxy.collect(&FakeProbes::default());
        let rules = check(&report, "gateway.rules");
        assert_eq!(rules.status, CheckStatus::Ok);
        assert!(rules.message.contains("не нужны"), "{rules:?}");
        assert!(
            report
                .checks
                .iter()
                .all(|check| check.name != "gateway.dns")
        );
    }

    #[test]
    fn tuning_warnings_do_not_fail_the_report() {
        let fixture = Fixture::new("doctor-tuning", "");
        let probes = FakeProbes {
            congestion: CongestionDecision::Skipped("bbr не поддерживается ядром".to_owned()),
            udp: Some("буфер UDP 212 КиБ, QUIC может работать медленно".to_owned()),
            ..FakeProbes::default()
        };
        let report = fixture.collect(&probes);
        assert_eq!(
            check(&report, "tuning.congestion").status,
            CheckStatus::Warn
        );
        assert_eq!(
            check(&report, "tuning.udp_buffers").status,
            CheckStatus::Warn
        );
        assert_eq!(report.failures, 0);
        assert_eq!(report.warnings, 2);
        assert!(report.ok);
        let human = render_human(&report);
        assert!(human.contains("предупреждений 2"), "{human}");
        assert!(human.contains("bbr не поддерживается"), "{human}");
        let json: Value = serde_json::from_str(&render_json(&report).unwrap()).unwrap();
        assert_eq!(json["ok"], true);
        assert_eq!(json["warnings"], 2);
    }

    #[test]
    fn xray_binary_and_cached_config_failures_are_reported() {
        let fixture = Fixture::new("doctor-xray", "");
        let probes = FakeProbes {
            binary: Err("xray.path не найден".to_owned()),
            xray_test: Err("xray отклонил конфиг".to_owned()),
            ..FakeProbes::default()
        };
        let report = fixture.collect(&probes);
        assert_eq!(check(&report, "xray.binary").status, CheckStatus::Fail);
        // Без бинарника кэшированный конфиг проверяется только как JSON.
        assert_eq!(check(&report, "xray.config").status, CheckStatus::Warn);
        assert!(!report.ok);

        let fixture = Fixture::new("doctor-xray-bad-config", "");
        fs::write(fixture.state.join("xray.json"), "{ broken").unwrap();
        let report = fixture.collect(&FakeProbes::default());
        let config = check(&report, "xray.config");
        assert_eq!(config.status, CheckStatus::Fail);
        assert!(config.message.contains("не JSON"), "{config:?}");
    }

    #[test]
    fn daemon_mode_mismatch_is_a_warning() {
        let fixture = Fixture::new(
            "doctor-mode",
            "[mode]\ntype = \"gateway\"\nkill_switch = false\n",
        );
        // Фейковый демон отвечает в режиме proxy, а настройки — gateway.
        let probes = FakeProbes {
            status: FakeStatus::Running(Box::new(daemon_status())),
            ..FakeProbes::default()
        };
        let report = fixture.collect(&probes);
        let status = check(&report, "daemon.status");
        assert_eq!(status.status, CheckStatus::Warn);
        assert!(status.message.contains("режим прокси"), "{status:?}");
        // В режиме gateway фейковые правила/днс проверяются как установленные.
        assert_eq!(check(&report, "gateway.rules").status, CheckStatus::Ok);
    }

    #[test]
    fn sensitive_reads_refuse_symlinks_and_stay_bounded() {
        let temp = TempDir::new("doctor-nofollow");
        let target = temp.path().join("target");
        write_private(&target, &format!("{}\n", "a".repeat(32)));
        let link = temp.path().join("link");
        symlink(&target, &link).unwrap();
        assert!(open_regular_nofollow(&link).is_err());
        let file = open_regular_nofollow(&target).unwrap();
        assert_eq!(read_bounded(file, MAX_MACHINE_ID_FILE).unwrap().len(), 33);

        let state = temp.path().join("state");
        fs::create_dir(&state).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        symlink(&target, state.join("machine-id")).unwrap();
        let check = machine_id_check(&state);
        assert_eq!(check.status, CheckStatus::Fail, "{check:?}");
        assert!(
            check.message.contains("не является обычным файлом"),
            "{check:?}"
        );
        assert!(
            check
                .hint
                .as_deref()
                .is_some_and(|hint| hint.contains("удалите")),
            "{check:?}"
        );

        let config = Config::from_toml_str(&config_text(""), &Env::new()).unwrap();
        let xray_target = temp.path().join("xray.json");
        write_private(&xray_target, "{}");
        let xray_link = temp.path().join("xray-link.json");
        symlink(&xray_target, &xray_link).unwrap();
        assert!(read_cached_xray(&xray_link, &config).is_err());
        let oversized = temp.path().join("oversized.json");
        File::create(&oversized)
            .unwrap()
            .set_len(MAX_CACHED_XRAY + 1)
            .unwrap();
        assert!(read_cached_xray(&oversized, &config).is_err());
    }

    #[test]
    fn path_control_characters_cannot_reach_terminal_or_json() {
        let temp = TempDir::new("doctor-control-paths");
        let config = temp.path().join("config\u{1b}[31m.toml");
        write_private(&config, &config_text(""));
        fs::set_permissions(&config, fs::Permissions::from_mode(0o644)).unwrap();
        let state = temp.path().join("state\u{1b}[32m");
        fs::create_dir(&state).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        let env: Env = [("RAYCAT_STATE_DIR".to_owned(), state.display().to_string())]
            .into_iter()
            .collect();
        let report = collect(Some(&config), &env, false, &FakeProbes::default());
        assert!(
            report.checks.iter().any(|check| {
                check.message.contains("config [31m.toml")
                    || check
                        .hint
                        .as_deref()
                        .is_some_and(|hint| hint.contains("config [31m.toml"))
            }),
            "путь с управляющим символом должен попасть в отчёт очищенным"
        );
        for check in &report.checks {
            assert!(!check.message.contains('\u{1b}'), "{check:?}");
            assert!(
                check
                    .hint
                    .as_deref()
                    .is_none_or(|hint| !hint.contains('\u{1b}')),
                "{check:?}"
            );
        }
        let human = render_human(&report);
        assert!(!human.contains('\u{1b}'), "{human}");
        let json = render_json(&report).unwrap();
        assert!(!json.contains('\u{1b}'), "{json}");
        assert!(!json.contains("\\u001b"), "{json}");
    }

    #[allow(unsafe_code)]
    fn make_fifo(path: &Path) {
        let name = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `name` — валидная NUL-терминированная строка; mkfifo создаёт файл по пути.
        let result = unsafe { libc::mkfifo(name.as_ptr(), 0o600) };
        assert_eq!(result, 0, "mkfifo: {}", io::Error::last_os_error());
    }

    #[test]
    fn fifo_is_refused_without_blocking_in_reads() {
        let temp = TempDir::new("doctor-fifo");
        let fifo = temp.path().join("fifo");
        make_fifo(&fifo);
        let error = open_regular_nofollow(&fifo).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(
            error.to_string().contains("не является обычным файлом"),
            "{error}"
        );

        let state = temp.path().join("state");
        fs::create_dir(&state).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        make_fifo(&state.join("machine-id"));
        let check = machine_id_check(&state);
        assert_eq!(check.status, CheckStatus::Fail, "{check:?}");
        assert!(
            check.message.contains("не является обычным файлом"),
            "{check:?}"
        );
    }
}
