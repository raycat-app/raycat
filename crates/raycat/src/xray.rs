//! Процесс xray: запуск, вывод в лог, остановка.

use std::ffi::{CString, OsStr};
use std::fs::{self, File};
use std::io;
use std::os::fd::{AsRawFd as _, FromRawFd as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tokio::io::{AsyncBufReadExt as _, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;

use crate::log::{debug, info, warn};
use crate::util::sanitize;

/// Переменные окружения, которые получает xray; остальное (ссылки подписок, свои
/// настройки) ему не нужно.
const PASSED_ENV: [&str; 4] = ["PATH", "TZ", "SSL_CERT_FILE", "SSL_CERT_DIR"];
const STOP_GRACE: Duration = Duration::from_secs(5);
/// Сколько ждать, пока задачи чтения вывода дочитают последние строки после выхода.
const READER_GRACE: Duration = Duration::from_secs(1);
const CHECK_TAIL_LINES: usize = 20;
/// Сколько ждать сокет API xray после запуска и с каким режимом его оставлять.
/// Umask в Docker может быть 0022, поэтому права выставляются явно.
const API_SOCKET_WAIT: Duration = Duration::from_secs(5);
const API_SOCKET_POLL: Duration = Duration::from_millis(20);
const API_SOCKET_MODE: u32 = 0o600;

pub(crate) struct Exit {
    pub(crate) status: String,
    pub(crate) uptime: Duration,
    /// xray вышел из-за занятого порта: конфиг можно пересобрать с другим портом.
    pub(crate) port_problem: bool,
}

struct Running {
    child: Child,
    started: Instant,
    readers: Vec<JoinHandle<()>>,
    port_problem: Arc<AtomicBool>,
}

pub(crate) struct Process {
    bin: PathBuf,
    config: PathBuf,
    memory_limit: u64,
    /// Unix-сокет API: переживает падение xray, поэтому перед запуском он удаляется.
    api_socket: PathBuf,
    running: Option<Running>,
    /// Подмена PID в тестах демона: проверка зависшего API без запуска xray.
    #[cfg(test)]
    test_pid: Option<u32>,
}

impl Process {
    pub(crate) fn new(
        bin: PathBuf,
        config: PathBuf,
        memory_limit: u64,
        api_socket: PathBuf,
    ) -> Self {
        Self {
            bin,
            config,
            memory_limit,
            api_socket,
            running: None,
            #[cfg(test)]
            test_pid: None,
        }
    }

    /// Номер процесса, пока xray работает.
    pub(crate) fn pid(&self) -> Option<u32> {
        #[cfg(test)]
        if let Some(pid) = self.test_pid {
            return Some(pid);
        }
        self.running.as_ref().and_then(|running| running.child.id())
    }

    #[cfg(test)]
    pub(crate) fn set_test_pid(&mut self, pid: Option<u32>) {
        self.test_pid = pid;
    }

    /// `xray run -c <файл>`; должен вызываться внутри рантайма tokio. Перед запуском
    /// проверяет бинарник, удаляет сокет прошлого процесса, после запуска ждёт новый
    /// сокет и ограничивает его права.
    pub(crate) async fn start(&mut self) -> Result<()> {
        let bin = checked_bin(&self.bin, crate::paths::is_root())?;
        // stop() уже дождался прошлого процесса, поэтому живой сокет здесь не удаляется.
        remove_stale_socket(&self.api_socket)?;
        let mut command = Command::new(&bin.exec);
        // argv[0] остаётся исходным путём: по нему видны процесс в ps/pgrep и журнале.
        command.arg0(&bin.display);
        command
            .arg("run")
            .arg("-c")
            .arg(&self.config)
            .env_clear()
            .env("GOMEMLIMIT", format!("{}B", self.memory_limit))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        pass_environment(|key, value| {
            command.env(key, value);
        });
        die_with_parent(&mut command);
        let mut child = command
            .spawn()
            .with_context(|| format!("не удалось запустить xray ({})", bin.display.display()))?;
        // Проверенный inode уже передан exec; дескриптор нужен был только до spawn.
        drop(bin);
        info!("xray запущен (pid {})", child.id().unwrap_or_default());
        let port_problem = Arc::new(AtomicBool::new(false));
        let mut readers = Vec::new();
        if let Some(stdout) = child.stdout.take() {
            readers.push(tokio::spawn(forward(stdout, Arc::clone(&port_problem))));
        }
        if let Some(stderr) = child.stderr.take() {
            readers.push(tokio::spawn(forward(stderr, Arc::clone(&port_problem))));
        }
        self.running = Some(Running {
            child,
            started: Instant::now(),
            readers,
            port_problem,
        });
        self.secure_api_socket().await;
        Ok(())
    }

    /// Ждёт появления сокета API и оставляет на нём права 0600. Проверки идут через
    /// tokio: цикл не блокирует остальные задачи демона.
    async fn secure_api_socket(&self) {
        let deadline = Instant::now() + API_SOCKET_WAIT;
        loop {
            match tokio::fs::symlink_metadata(&self.api_socket).await {
                Ok(meta) if meta.file_type().is_socket() => break,
                Ok(_) => {
                    warn!(
                        "{} существует и не является сокетом: права API xray не выставлены",
                        self.api_socket.display()
                    );
                    return;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    warn!(
                        "не удалось проверить сокет API {}: {error}",
                        self.api_socket.display()
                    );
                    return;
                }
            }
            if Instant::now() >= deadline {
                warn!(
                    "xray не создал сокет API {} за {} с",
                    self.api_socket.display(),
                    API_SOCKET_WAIT.as_secs()
                );
                return;
            }
            tokio::time::sleep(API_SOCKET_POLL).await;
        }
        if let Err(error) = tokio::fs::set_permissions(
            &self.api_socket,
            fs::Permissions::from_mode(API_SOCKET_MODE),
        )
        .await
        {
            warn!(
                "не удалось ограничить права сокета API {}: {error}",
                self.api_socket.display()
            );
        }
    }

    /// Ждёт завершения процесса; пока процесса нет, не завершается никогда.
    pub(crate) async fn exited(&mut self) -> Exit {
        let Some(running) = &mut self.running else {
            return std::future::pending::<Exit>().await;
        };
        let status = running.child.wait().await;
        let uptime = running.started.elapsed();
        let readers = std::mem::take(&mut running.readers);
        let port_problem = Arc::clone(&running.port_problem);
        self.running = None;
        // Последние строки вывода объясняют выход: дочитываем их до конца, но не вечно.
        for reader in readers {
            let _ = tokio::time::timeout(READER_GRACE, reader).await;
        }
        Exit {
            status: match status {
                Ok(status) => status.to_string(),
                Err(error) => format!("ошибка ожидания: {error}"),
            },
            uptime,
            port_problem: port_problem.load(Ordering::Relaxed),
        }
    }

    /// SIGTERM, через 5 секунд SIGKILL.
    pub(crate) async fn stop(&mut self) {
        let Some(mut running) = self.running.take() else {
            return;
        };
        if let Some(pid) = running
            .child
            .id()
            .and_then(|id| libc::pid_t::try_from(id).ok())
        {
            terminate(pid);
        }
        if tokio::time::timeout(STOP_GRACE, running.child.wait())
            .await
            .is_err()
        {
            warn!(
                "xray не завершился за {} с, останавливаю принудительно",
                STOP_GRACE.as_secs()
            );
            let _ = running.child.kill().await;
        }
        info!("xray остановлен");
    }
}

/// Удаляет сокет, оставшийся от упавшего xray. Файл другого вида и ссылку не трогает:
/// подменённый путь не должен уводить запись за пределы каталога.
fn remove_stale_socket(path: &Path) -> Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("не удалось проверить сокет API {}", path.display()));
        }
    };
    if !meta.file_type().is_socket() {
        bail!(
            "{} уже существует и не является сокетом: удалите его вручную",
            path.display()
        );
    }
    // Живой сокет не трогаем: после падения демона xray может ещё завершаться.
    match std::os::unix::net::UnixStream::connect(path) {
        Ok(_) => bail!(
            "на {} уже слушает другой процесс: дождитесь его остановки или удалите сокет вручную",
            path.display()
        ),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
            ) => {}
        Err(error) => {
            return Err(error)
                .with_context(|| format!("не удалось проверить сокет API {}", path.display()));
        }
    }
    fs::remove_file(path)
        .with_context(|| format!("не удалось удалить старый сокет API {}", path.display()))
}

fn pass_environment(mut set: impl FnMut(&str, std::ffi::OsString)) {
    for key in PASSED_ENV {
        if let Some(value) = std::env::var_os(key) {
            set(key, value);
        }
    }
}

#[allow(unsafe_code)]
fn terminate(pid: libc::pid_t) {
    // SAFETY: kill(2) не трогает память процесса; pid принадлежит нашему дочернему
    // процессу, который ещё не собран (wait не завершался).
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
}

/// Если raycat убит, xray получает SIGTERM и не остаётся держать порт.
#[allow(unsafe_code)]
fn die_with_parent(command: &mut Command) {
    // SAFETY: getpid не имеет побочных эффектов.
    let parent = unsafe { libc::getpid() };
    let signal = libc::c_ulong::try_from(libc::SIGTERM).unwrap_or(15);
    // SAFETY: между fork и exec вызываются только prctl, getppid и _exit: все
    // async-signal-safe и не выделяют память.
    unsafe {
        command.pre_exec(move || {
            libc::prctl(libc::PR_SET_PDEATHSIG, signal);
            // Родитель мог умереть до вызова prctl.
            if libc::getppid() != parent {
                libc::_exit(1);
            }
            Ok(())
        });
    }
}

async fn forward(reader: impl AsyncRead + Unpin, port_problem: Arc<AtomicBool>) {
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        report(&line, &port_problem);
    }
}

/// Вывод xray идёт на уровне debug; предупреждением становится только то, что говорит
/// о проблеме самого xray. Ошибки соединений с мёртвыми узлами (`failed to dial`,
/// `failed to resolve ip`) сюда не относятся: состояние узлов показывает выбор узла.
fn report(line: &str, port_problem: &AtomicBool) {
    let text = sanitize(strip_timestamp(line.trim()));
    if text.is_empty() {
        return;
    }
    if is_port_problem(&text) {
        port_problem.store(true, Ordering::Relaxed);
    }
    if is_xray_problem(&text) {
        warn!("xray: {text}");
    } else {
        debug!("xray: {text}");
    }
}

/// Занятый порт: xray не смог открыть вход или API. Это повод пересобрать конфиг
/// с другим служебным портом, а не повторять запуск с тем же.
fn is_port_problem(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("address already in use") || lower.contains("failed to listen")
}

fn is_xray_problem(text: &str) -> bool {
    const MARKERS: [&str; 6] = [
        "failed to start",
        "failed to load config",
        "failed to listen",
        "address already in use",
        "panic:",
        "fatal error",
    ];
    let lower = text.to_ascii_lowercase();
    MARKERS.iter().any(|marker| lower.contains(marker))
        || (text.contains("[Error]") && text.contains("infra/conf"))
}

/// xray начинает строку со своей даты (`2026/09/30 12:00:00.123456 [Warning] …`).
fn strip_timestamp(line: &str) -> &str {
    let Some(index) = line.find('[') else {
        return line;
    };
    let head = line.get(..index).unwrap_or_default();
    let is_date = !head.is_empty()
        && head
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '/' | ':' | '.' | ' '));
    if is_date {
        line.get(index..).unwrap_or(line)
    } else {
        line
    }
}

/// Проверенный для запуска файл xray. Для root это открытый дескриптор проверенного
/// inode: запускается `/proc/self/fd/N`, а не исходный путь, поэтому подменить путь
/// между проверкой и exec нельзя.
struct CheckedBin {
    display: PathBuf,
    exec: PathBuf,
    _guard: Option<File>,
}

/// root-демон запускает файл из настроек, поэтому `xray.path` должен быть root-овым,
/// исполняемым и лежать там, где другой пользователь не может его подменить. Для
/// обычного пользователя проверок нет: он запускает свой файл от своего имени.
pub(crate) fn check_bin(path: &Path, root: bool) -> Result<()> {
    checked_bin(path, root).map(|_| ())
}

fn checked_bin(path: &Path, root: bool) -> Result<CheckedBin> {
    if !root {
        return Ok(CheckedBin {
            display: path.to_path_buf(),
            exec: path.to_path_buf(),
            _guard: None,
        });
    }
    if !path.is_absolute() {
        bail!("xray.path должен быть абсолютным путём: {}", path.display());
    }
    let canonical = fs::canonicalize(path)
        .with_context(|| format!("не удалось прочитать xray.path {}", path.display()))?;
    let (file, meta) = open_verified(path)?;
    let (_canonical_file, canonical_meta) = open_verified(&canonical).with_context(|| {
        format!(
            "не удалось проверить канонический путь {}",
            canonical.display()
        )
    })?;
    if (meta.dev(), meta.ino()) != (canonical_meta.dev(), canonical_meta.ino()) {
        bail!(
            "xray.path {} во время проверки указывает на другой файл ({})",
            path.display(),
            canonical.display()
        );
    }
    let fd = file.as_raw_fd();
    Ok(CheckedBin {
        display: path.to_path_buf(),
        exec: PathBuf::from(format!("/proc/self/fd/{fd}")),
        _guard: Some(file),
    })
}

/// Проходит путь по компонентам через `openat`/`O_NOFOLLOW`, проверяя владельца root,
/// отсутствие записи группе/всем и отсутствие символических ссылок у файла и каталогов.
fn open_verified(path: &Path) -> Result<(File, fs::Metadata)> {
    let mut dir = open_root_dir()?;
    let mut dirs: Vec<(PathBuf, fs::Metadata)> = Vec::new();
    dirs.push((
        PathBuf::from("/"),
        dir.metadata().context("не удалось прочитать /")?,
    ));
    let mut display = PathBuf::from("/");
    let components: Vec<Component<'_>> = path
        .components()
        .filter(|component| !matches!(component, Component::RootDir | Component::CurDir))
        .collect();
    if components.is_empty() {
        bail!("xray.path {} не является обычным файлом", path.display());
    }
    for (index, component) in components.iter().enumerate() {
        let last = index + 1 == components.len();
        match component {
            Component::Normal(name) => {
                display.push(name);
                if is_symlink(&dir, name)? {
                    return Err(symlink_in_bin_path(&display));
                }
                if last {
                    let file = openat_nofollow(&dir, name, libc::O_RDONLY)
                        .map_err(|error| bin_open_error(&error, &display))?;
                    let meta = file.metadata().with_context(|| {
                        format!("не удалось прочитать xray.path {}", display.display())
                    })?;
                    if !meta.is_file() {
                        bail!("xray.path {} не является обычным файлом", display.display());
                    }
                    if meta.permissions().mode() & 0o111 == 0 {
                        bail!("xray.path {} не исполняемый", display.display());
                    }
                    if let Some(message) = bin_mode_problem(&display, meta.permissions().mode()) {
                        bail!("{message}");
                    }
                    if let Some(message) = bin_owner_problem(&display, meta.uid()) {
                        bail!("{message}");
                    }
                    for (dir_path, dir_meta) in &dirs {
                        check_dir_metadata(dir_path, dir_meta)?;
                    }
                    return Ok((file, meta));
                }
                let next = openat_nofollow(&dir, name, libc::O_RDONLY | libc::O_DIRECTORY)
                    .map_err(|error| bin_open_error(&error, &display))?;
                let meta = next.metadata().with_context(|| {
                    format!("не удалось прочитать каталог {}", display.display())
                })?;
                dirs.push((display.clone(), meta));
                dir = next;
            }
            Component::ParentDir => {
                display.push("..");
                if last {
                    bail!("xray.path {} не является обычным файлом", display.display());
                }
                let next =
                    openat_nofollow(&dir, OsStr::new(".."), libc::O_RDONLY | libc::O_DIRECTORY)
                        .map_err(|error| bin_open_error(&error, &display))?;
                let meta = next.metadata().with_context(|| {
                    format!("не удалось прочитать каталог {}", display.display())
                })?;
                dirs.push((display.clone(), meta));
                dir = next;
            }
            Component::RootDir | Component::CurDir => {}
            Component::Prefix(_) => bail!(
                "xray.path {} содержит неподдерживаемый префикс",
                path.display()
            ),
        }
    }
    bail!("xray.path {} не является обычным файлом", path.display())
}

fn check_dir_metadata(path: &Path, meta: &fs::Metadata) -> Result<()> {
    if !meta.is_dir() {
        bail!("{} не является каталогом", path.display());
    }
    if meta.uid() != 0 {
        bail!(
            "каталог {} принадлежит uid {}, а демон работает от root; передайте его root: chown 0:0 {}",
            path.display(),
            meta.uid(),
            path.display()
        );
    }
    if let Some(message) = world_writable_problem(path, meta.permissions().mode()) {
        bail!("{message}");
    }
    Ok(())
}

fn symlink_in_bin_path(path: &Path) -> anyhow::Error {
    anyhow::anyhow!(
        "путь xray.path {} содержит символическую ссылку; root-демон по ссылкам не ходит",
        path.display()
    )
}

fn bin_open_error(error: &io::Error, display: &Path) -> anyhow::Error {
    match error.raw_os_error() {
        Some(libc::ELOOP) => symlink_in_bin_path(display),
        Some(libc::ENOTDIR) => anyhow::anyhow!(
            "путь xray.path {} содержит символическую ссылку или не является каталогом",
            display.display()
        ),
        _ => anyhow::anyhow!("не удалось открыть {}: {error}", display.display()),
    }
}

#[allow(unsafe_code)]
fn open_root_dir() -> Result<File> {
    let root = CString::new("/").map_err(|_| anyhow::anyhow!("некорректный путь /"))?;
    // SAFETY: root — валидная C-строка; open не трогает память процесса.
    let fd = unsafe {
        libc::open(
            root.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error()).context("не удалось открыть /");
    }
    // SAFETY: fd только что успешно открыт и принадлежит нам.
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[allow(unsafe_code)]
fn is_symlink(dir: &File, name: &OsStr) -> Result<bool> {
    let name =
        CString::new(name.as_bytes()).map_err(|_| anyhow::anyhow!("имя в пути содержит NUL"))?;
    // SAFETY: fstatat заполняет stat; указатель на имя валиден, AT_SYMLINK_NOFOLLOW
    // не разыменовывает ссылку.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: аргументы валидны.
    let result = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            &raw mut stat,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error())
            .context("не удалось проверить компонент пути xray.path");
    }
    Ok((stat.st_mode & libc::S_IFMT) == libc::S_IFLNK)
}

#[allow(unsafe_code)]
fn openat_nofollow(dir: &File, name: &OsStr, flags: i32) -> io::Result<File> {
    let name = CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "имя содержит NUL"))?;
    // SAFETY: dir — живой дескриптор каталога, name — валидная C-строка.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd только что успешно открыт.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Файл xray, запускаемый от root, должен принадлежать root.
fn bin_owner_problem(path: &Path, owner: u32) -> Option<String> {
    (owner != 0).then(|| {
        format!(
            "xray.path {} принадлежит uid {owner}, а демон работает от root; передайте файл root: chown 0:0 {}",
            path.display(),
            path.display()
        )
    })
}

/// Исполняемый файл, доступный на запись группе или всем, может подменить любой
/// пользователь — до запуска от root это недопустимо.
fn bin_mode_problem(path: &Path, mode: u32) -> Option<String> {
    (mode & 0o022 != 0).then(|| {
        format!(
            "xray.path {} доступен на запись группе или всем (права {:03o}); нужны права 0755",
            path.display(),
            mode & 0o777
        )
    })
}

/// Каталог, доступный на запись группе или всем, позволяет подменить файл, даже если сам
/// файл принадлежит root. Sticky bit (`/tmp`) не спасает: рядом можно создать свой
/// каталог/файл и подменить путь целиком, поэтому такой путь тоже отклоняется.
fn world_writable_problem(path: &Path, mode: u32) -> Option<String> {
    (mode & 0o022 != 0).then(|| {
        format!(
            "каталог {} доступен на запись группе или всем; xray.path от root не запускается из такого каталога",
            path.display()
        )
    })
}

/// `xray run -test -c <файл>`: разбор конфига без запуска.
pub(crate) fn test_config(bin: &Path, config: &Path) -> Result<()> {
    let checked = checked_bin(bin, crate::paths::is_root())?;
    let mut command = std::process::Command::new(&checked.exec);
    command
        .args(["run", "-test", "-c"])
        .arg(config)
        .env_clear()
        .stdin(Stdio::null());
    pass_environment(|key, value| {
        command.env(key, value);
    });
    let output = command
        .output()
        .with_context(|| format!("не удалось запустить xray ({})", checked.display.display()))?;
    if output.status.success() {
        return Ok(());
    }
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    let tail = lines
        .iter()
        .skip(lines.len().saturating_sub(CHECK_TAIL_LINES))
        .map(|line| sanitize(line))
        .collect::<Vec<_>>()
        .join("\n");
    bail!("xray отклонил конфиг ({}):\n{tail}", output.status)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::os::unix::net::UnixListener;

    use crate::testing::TempDir;

    use super::*;

    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn config(dir: &Path) -> PathBuf {
        let path = dir.join("config.json");
        fs::write(&path, "{}").unwrap();
        path
    }

    #[tokio::test]
    async fn a_missing_binary_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let mut process = Process::new(
            dir.path().join("absent"),
            config(dir.path()),
            1024 * 1024,
            dir.path().join("xray-api.sock"),
        );

        let text = format!("{:#}", process.start().await.unwrap_err());

        assert!(text.contains("не удалось запустить xray"), "{text}");
        assert!(process.pid().is_none());
    }

    #[tokio::test]
    async fn a_non_executable_binary_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let bin = script(dir.path(), "xray", "exit 0");
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o644)).unwrap();
        let mut process = Process::new(
            bin,
            config(dir.path()),
            1024 * 1024,
            dir.path().join("xray-api.sock"),
        );

        let text = format!("{:#}", process.start().await.unwrap_err());

        assert!(text.contains("не удалось запустить xray"), "{text}");
        assert!(process.pid().is_none());
    }

    #[tokio::test]
    async fn the_environment_is_cleared_except_the_whitelist() {
        let dir = tempfile::tempdir().unwrap();
        let bin = script(
            dir.path(),
            "xray",
            "env > \"${0%/*}/env.new\"\nmv \"${0%/*}/env.new\" \"${0%/*}/env.txt\"\nexec sleep 30",
        );
        let mut process = Process::new(
            bin,
            config(dir.path()),
            1024 * 1024,
            dir.path().join("xray-api.sock"),
        );
        process.start().await.unwrap();

        let path = dir.path().join("env.txt");
        // Скрипт пишет env во временный файл и переименовывает его: иначе тест
        // может прочитать пустой файл сразу после создания.
        for _ in 0..100 {
            if let Ok(text) = fs::read_to_string(&path)
                && text.contains("GOMEMLIMIT=1048576B")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let env = fs::read_to_string(&path).unwrap();
        let keys: Vec<&str> = env
            .lines()
            .filter_map(|line| line.split_once('=').map(|(key, _)| key))
            .collect();

        // GOMEMLIMIT задаёт сам Process, остальное — только из белого списка.
        assert!(
            env.lines().any(|line| line == "GOMEMLIMIT=1048576B"),
            "{env}"
        );
        if let Some(path) = std::env::var_os("PATH") {
            let expected = format!("PATH={}", path.to_string_lossy());
            assert!(env.lines().any(|line| line == expected), "{env}");
        }
        for key in ["HOME", "CARGO_MANIFEST_DIR", "CARGO_PKG_NAME"] {
            assert!(
                !keys.contains(&key),
                "переменная {key} утекла в xray:\n{env}"
            );
        }
        process.stop().await;
    }

    #[tokio::test]
    async fn a_process_that_ignores_sigterm_is_killed() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("term.txt");
        let ready = dir.path().join("ready.txt");
        let bin = script(
            dir.path(),
            "xray",
            &format!(
                "trap 'echo term > {}' TERM\n: > {}\nwhile :; do sleep 0.1; done",
                marker.display(),
                ready.display()
            ),
        );
        let mut process = Process::new(
            bin,
            config(dir.path()),
            1024 * 1024,
            dir.path().join("xray-api.sock"),
        );
        process.start().await.unwrap();
        for _ in 0..100 {
            if ready.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            ready.exists(),
            "скрипт не успел установить обработчик SIGTERM"
        );

        let started = Instant::now();
        process.stop().await;

        assert!(started.elapsed() >= STOP_GRACE.saturating_sub(Duration::from_secs(1)));
        assert!(marker.exists(), "SIGTERM не дошёл до процесса");
        assert!(process.pid().is_none());
    }

    #[tokio::test]
    async fn a_clean_exit_reports_the_status() {
        let dir = tempfile::tempdir().unwrap();
        let bin = script(dir.path(), "xray", "sleep 0.2\nexit 3");
        let mut process = Process::new(
            bin,
            config(dir.path()),
            1024 * 1024,
            dir.path().join("xray-api.sock"),
        );
        process.start().await.unwrap();

        let exit = process.exited().await;

        assert_eq!(exit.status, "exit status: 3");
        assert!(exit.uptime >= Duration::from_millis(100));
        assert!(process.pid().is_none());
    }

    #[test]
    fn a_rejected_config_reports_the_tail() {
        let dir = tempfile::tempdir().unwrap();
        let body = (1..=30)
            .map(|number| format!("echo 'ошибка {number}'"))
            .collect::<Vec<_>>()
            .join("\n");
        let bin = script(dir.path(), "xray", &format!("{body}\nexit 1"));

        let text = format!("{:#}", test_config(&bin, &config(dir.path())).unwrap_err());

        assert!(text.contains("xray отклонил конфиг"), "{text}");
        assert!(text.contains("ошибка 30"), "{text}");
        assert!(
            !text.contains("ошибка 1\n"),
            "хвост длиннее 20 строк:\n{text}"
        );
    }

    #[test]
    fn an_accepted_config_is_ok() {
        let dir = tempfile::tempdir().unwrap();
        let bin = script(dir.path(), "xray", "exit 0");
        assert!(test_config(&bin, &config(dir.path())).is_ok());
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("raycat-xray-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_root_xray_policy_names_owner_and_world_writable_directories() {
        let path = Path::new("/usr/libexec/raycat/xray");
        assert!(bin_owner_problem(path, 0).is_none());
        let owner = bin_owner_problem(path, 1000).unwrap();
        assert!(owner.contains("uid 1000"));
        assert!(owner.contains("chown 0:0"));
        assert!(bin_mode_problem(Path::new("/usr/libexec/raycat/xray"), 0o755).is_none());
        assert!(bin_mode_problem(Path::new("/usr/libexec/raycat/xray"), 0o775).is_some());
        assert!(world_writable_problem(Path::new("/tmp"), 0o1777).is_some());
        assert!(world_writable_problem(Path::new("/usr/lib"), 0o775).is_some());
        assert!(world_writable_problem(Path::new("/usr/bin"), 0o755).is_none());
    }

    #[test]
    fn a_root_xray_from_a_world_writable_directory_is_refused() {
        let dir = scratch("bin");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o777)).unwrap();
        let bin = dir.join("xray");
        fs::write(&bin, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(check_bin(&bin, false).is_ok());

        // Проверка компонентов не зависит от root: /tmp доступен на запись всем.
        let target = fs::canonicalize(&bin).unwrap();
        let error = format!("{:#}", open_verified(&target).unwrap_err());
        assert!(
            error.contains("запись группе или всем") || error.contains("принадлежит uid"),
            "{error}"
        );

        // Полная проверка от root тоже отказывает; причина в CI зависит от владельца.
        let error = format!("{:#}", check_bin(&bin, true).unwrap_err());
        assert!(
            error.contains("принадлежит uid") || error.contains("запись"),
            "root-проверка не отклонила файл из world-writable каталога: {error}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_symlink_component_is_detected_and_reported() {
        let dir = scratch("symlink");
        let target = dir.join("real");
        fs::write(&target, "x").unwrap();
        let link = dir.join("link");
        symlink(&target, &link).unwrap();
        let dir_file = File::open(&dir).unwrap();
        assert!(!is_symlink(&dir_file, OsStr::new("real")).unwrap());
        assert!(is_symlink(&dir_file, OsStr::new("link")).unwrap());
        let message = symlink_in_bin_path(&link).to_string();
        assert!(message.contains("ссылк"), "{message}");
        let error = format!("{:#}", open_verified(&link).unwrap_err());
        assert!(error.contains("ссылк"), "{error}");
        let error = format!("{:#}", check_bin(&link, true).unwrap_err());
        assert!(error.contains("ссылк"), "{error}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stale_socket_is_removed() {
        let temp = TempDir::new("xray-stale-socket");
        let path = temp.path().join("xray-api.sock");
        drop(UnixListener::bind(&path).unwrap());

        remove_stale_socket(&path).unwrap();

        assert!(!path.exists());
    }

    #[test]
    fn a_live_socket_is_not_removed() {
        let temp = TempDir::new("xray-live-socket");
        let path = temp.path().join("xray-api.sock");
        let _listener = UnixListener::bind(&path).unwrap();

        let error = remove_stale_socket(&path).unwrap_err();

        assert!(error.to_string().contains("уже слушает"), "{error}");
        assert!(path.exists());
    }

    #[test]
    fn a_regular_file_or_symlink_is_not_removed() {
        let temp = TempDir::new("xray-foreign-file");
        let file = temp.path().join("xray-api.sock");
        fs::write(&file, "not a socket").unwrap();
        let error = remove_stale_socket(&file).unwrap_err();
        assert!(error.to_string().contains("не является сокетом"), "{error}");
        assert!(file.exists());

        let target = temp.path().join("target");
        fs::write(&target, "target").unwrap();
        let link = temp.path().join("link.sock");
        symlink(&target, &link).unwrap();
        let error = remove_stale_socket(&link).unwrap_err();
        assert!(error.to_string().contains("не является сокетом"), "{error}");
        assert!(link.exists());
        assert!(target.exists());
    }

    #[test]
    fn a_missing_socket_is_nothing_to_remove() {
        let temp = TempDir::new("xray-no-socket");
        assert!(remove_stale_socket(&temp.path().join("xray-api.sock")).is_ok());
    }

    #[tokio::test]
    async fn the_api_socket_gets_private_permissions() {
        let temp = TempDir::new("xray-socket-mode");
        let socket = temp.path().join("xray-api.sock");
        let _listener = UnixListener::bind(&socket).unwrap();
        let process = Process::new(
            PathBuf::from("/bin/false"),
            temp.path().join("xray.json"),
            0,
            socket.clone(),
        );

        process.secure_api_socket().await;

        let mode = fs::metadata(&socket).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, API_SOCKET_MODE);
    }

    #[test]
    fn timestamps_are_stripped() {
        assert_eq!(
            strip_timestamp("2026/09/30 12:00:00.123456 [Warning] core: something"),
            "[Warning] core: something"
        );
        assert_eq!(
            strip_timestamp("2026/09/30 12:00:00 [Error] app/dns: failed"),
            "[Error] app/dns: failed"
        );
    }

    #[test]
    fn dead_node_errors_are_not_xray_problems() {
        for line in [
            "[Error] transport/internet/websocket: failed to dial to (wss://example.com/ws): dial tcp: i/o timeout",
            "[Error] app/proxyman/outbound: failed to resolve ip > returning nil for domain 33",
            "[Warning] proxy/http: failed to read response from 203.0.113.5:80 > unexpected EOF",
            "[Info] infra/conf/serial: Reading config: &{Name:/x/xray.json Format:json}",
        ] {
            assert!(!is_xray_problem(line), "{line}");
        }
    }

    #[test]
    fn config_and_port_failures_are_xray_problems() {
        for line in [
            "Failed to start: main: failed to load config files: [/x/xray.json] > invalid",
            "[Error] infra/conf: unknown protocol foo",
            "[Warning] app/proxyman/inbound: failed to listen TCP on 127.0.0.1:7890 > listen tcp 127.0.0.1:7890: bind: address already in use",
            "panic: runtime error: invalid memory address",
        ] {
            assert!(is_xray_problem(line), "{line}");
        }
    }

    #[test]
    fn only_listen_failures_ask_for_another_port() {
        assert!(is_port_problem(
            "[Warning] app/proxyman/inbound: failed to listen TCP on 127.0.0.1:7890 > listen tcp: bind: address already in use"
        ));
        assert!(is_port_problem("Failed to start: Address already in use"));
        assert!(!is_port_problem(
            "[Error] transport/internet/websocket: failed to dial to (wss://example.com/ws): i/o timeout"
        ));
        assert!(!is_port_problem(
            "Failed to start: main: failed to load config files: invalid"
        ));
    }

    #[test]
    fn other_lines_are_left_alone() {
        assert_eq!(
            strip_timestamp("Xray 26.9.9 started"),
            "Xray 26.9.9 started"
        );
        assert_eq!(strip_timestamp("[Info] core: ok"), "[Info] core: ok");
        assert_eq!(
            strip_timestamp("failed to load [config]"),
            "failed to load [config]"
        );
        assert_eq!(strip_timestamp(""), "");
    }
}
