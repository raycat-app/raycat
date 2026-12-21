//! `raycat init`: мастер файла настроек. Спрашивает то, что не задано флагами, пишет файл
//! с правами 0600 и проверяет его той же загрузкой, что делает демон.

use std::fmt;
use std::fs::{self, DirBuilder};
use std::io::{self, BufRead, IsTerminal as _, Read, Write};
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, anyhow, bail};
use clap::ArgMatches;
use raycat_config::{Config, Env, Error as ConfigError};
use raycat_subscription::redact;

use crate::cli;
use crate::paths;

/// Пример настроек из репозитория: мастер пишет его же, с подставленными ответами.
const TEMPLATE: &str = include_str!("../../../deploy/config.example.toml");
const TEMPLATE_URL: &str = "https://example.com/sub/REPLACE-WITH-YOUR-LINK";
const SYSTEMD_DIR: &str = "/run/systemd/system";
const SUBSCRIPTION_NAME: &str = "main";
const MAX_LINK_FILE_BYTES: usize = 4096;
const MAX_CONFIG_BYTES: u64 = 1 << 20;
const STDIN_LINK: &str = "-";
const ARGV_WARNING: &str = "внимание: --subscription остаётся в /proc/<pid>/cmdline и в истории \
                            оболочки; передайте ссылку через stdin: raycat init --subscription-file -";
const CTRL_C: u8 = 0x03;
const CTRL_D: u8 = 0x04;
const BACKSPACE: u8 = 0x08;
const DELETE: u8 = 0x7f;
const INTERRUPTED_EXIT: i32 = 130;
const APP_OPTIONS: [&str; 2] = ["Happ", "INCY"];
const HAPP_PLATFORM_OPTIONS: [&str; 2] = ["Windows", "Android"];
const INCY_PLATFORM_OPTIONS: [&str; 2] = ["Android", "Desktop"];
const MODE_OPTIONS: [&str; 3] = [
    "прокси 127.0.0.1:7890",
    "шлюз для всего сервера",
    "шлюз для сервера и локальной сети",
];
const PLATFORM_HINT: &str =
    "Если провайдер не отдаст узлы, попробуйте другую платформу: raycat init --force";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppChoice {
    Happ,
    Incy,
}

impl AppChoice {
    fn key(self) -> &'static str {
        match self {
            Self::Happ => "happ",
            Self::Incy => "incy",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlatformChoice {
    Windows,
    Android,
    Desktop,
}

impl PlatformChoice {
    fn key(self) -> &'static str {
        match self {
            Self::Windows => "windows",
            Self::Android => "android",
            Self::Desktop => "desktop",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModeChoice {
    Proxy,
    Gateway,
    GatewayLan,
}

impl ModeChoice {
    fn key(self) -> &'static str {
        match self {
            Self::Proxy => "proxy",
            Self::Gateway => "gateway",
            Self::GatewayLan => "gateway + lan",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Answers {
    url: String,
    app: AppChoice,
    platform: PlatformChoice,
    mode: ModeChoice,
}

#[derive(Debug, Default)]
struct Flags {
    config: Option<PathBuf>,
    force: bool,
    subscription: Option<String>,
    subscription_file: Option<PathBuf>,
    app: Option<AppChoice>,
    platform: Option<PlatformChoice>,
    mode: Option<ModeChoice>,
}

impl Flags {
    fn from_matches(sub: &ArgMatches) -> Result<Self> {
        let app = sub
            .get_one::<String>("app")
            .map(|value| match value.as_str() {
                "incy" => AppChoice::Incy,
                _ => AppChoice::Happ,
            });
        let platform = sub
            .get_one::<String>("platform")
            .map(|value| match value.as_str() {
                "android" => PlatformChoice::Android,
                "desktop" => PlatformChoice::Desktop,
                _ => PlatformChoice::Windows,
            });
        if let (Some(app), Some(platform)) = (app, platform) {
            ensure_platform(app, platform)?;
        }
        let mode = combine_mode(
            sub.get_one::<String>("mode").map(String::as_str),
            sub.get_flag("lan"),
        )?;
        Ok(Self {
            config: cli::config_path(sub).cloned(),
            force: sub.get_flag("force"),
            subscription: sub.get_one::<String>("subscription").cloned(),
            subscription_file: sub.get_one::<PathBuf>("subscription-file").cloned(),
            app,
            platform,
            mode,
        })
    }

    /// Ссылка из флага, проверенная теми же правилами, что и настройки.
    fn link(&self) -> Result<Option<String>> {
        if let Some(warning) = self.argv_warning() {
            let _ = writeln!(io::stderr(), "{warning}");
        }
        let (source, text) = match (&self.subscription, &self.subscription_file) {
            (Some(url), _) => ("ссылка подписки".to_owned(), url.clone()),
            (None, Some(path)) => (
                format!("файл {}", path.display()),
                read_link_file(path, crate::paths::is_root())?,
            ),
            (None, None) => return Ok(None),
        };
        let url = text.trim().to_owned();
        match link_problem(&url) {
            None => Ok(Some(url)),
            Some(problem) => bail!("{source}: {problem}"),
        }
    }

    /// Предупреждение о ссылке в argv: её видно в `/proc/<pid>/cmdline`, пока идёт мастер.
    fn argv_warning(&self) -> Option<&'static str> {
        self.subscription.as_ref().map(|_| ARGV_WARNING)
    }
}

fn platform_allowed(app: AppChoice, platform: PlatformChoice) -> bool {
    matches!(
        (app, platform),
        (
            AppChoice::Happ,
            PlatformChoice::Windows | PlatformChoice::Android
        ) | (
            AppChoice::Incy,
            PlatformChoice::Android | PlatformChoice::Desktop
        )
    )
}

fn ensure_platform(app: AppChoice, platform: PlatformChoice) -> Result<()> {
    if platform_allowed(app, platform) {
        return Ok(());
    }
    bail!(
        "{}",
        match app {
            AppChoice::Incy => "для incy доступны платформы android и desktop",
            AppChoice::Happ => "для happ доступны платформы windows и android",
        }
    )
}

fn combine_mode(mode: Option<&str>, lan: bool) -> Result<Option<ModeChoice>> {
    Ok(match (mode, lan) {
        (Some("proxy"), true) => bail!("--lan работает только с --mode gateway"),
        (Some("proxy"), false) => Some(ModeChoice::Proxy),
        (_, true) => Some(ModeChoice::GatewayLan),
        (Some(_), false) => Some(ModeChoice::Gateway),
        (None, false) => None,
    })
}

fn read_link_file(path: &Path, root: bool) -> Result<String> {
    if path == Path::new(STDIN_LINK) {
        let mut bytes = Vec::new();
        io::stdin()
            .lock()
            .take(MAX_LINK_FILE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .context("не удалось прочитать стандартный ввод")?;
        if bytes.len() > MAX_LINK_FILE_BYTES {
            bail!("стандартный ввод длиннее 4 КиБ");
        }
        return String::from_utf8(bytes).context("стандартный ввод не в UTF-8");
    }
    // Читаем не больше предела + 1 байт: файл может быть огромным или /dev/zero,
    // и fs::read целиком съел бы память до проверки длины. Root не идёт по ссылкам.
    let bytes = raycat_config::read_private(path, root, MAX_LINK_FILE_BYTES as u64)
        .map_err(|message| anyhow!("{message}"))?;
    String::from_utf8(bytes).with_context(|| format!("файл {} не в UTF-8", path.display()))
}

/// Ошибка ссылки так, как её выдают настройки (с замаскированной ссылкой), или `None`.
fn link_problem(url: &str) -> Option<String> {
    let text = format!(
        "[[subscription]]\nname = \"{SUBSCRIPTION_NAME}\"\nurl = {}\napp = \"happ\"\nplatform = \"windows\"\n",
        toml_string(url)
    );
    match Config::from_toml_str(&text, &Env::new()) {
        Ok(_) => None,
        Err(ConfigError::Invalid(problems)) => problems
            .iter()
            .find(|problem| problem.field() == "subscription[0].url")
            .map(|problem| problem.message().to_owned()),
        Err(_) => Some("ссылка не похожа на ссылку подписки".to_owned()),
    }
}

pub(crate) fn run(sub: &ArgMatches, env: &Env) -> Result<()> {
    match wizard(sub, env) {
        Err(error) if error.is::<Interrupted>() => {
            let _ = writeln!(io::stderr(), "\n{error}");
            std::process::exit(INTERRUPTED_EXIT);
        }
        other => other,
    }
}

fn wizard(sub: &ArgMatches, env: &Env) -> Result<()> {
    let flags = Flags::from_matches(sub)?;
    // Тот же выбор, что у демона (`--config`, затем RAYCAT_CONFIG). Файл по умолчанию
    // берётся всегда: `|_| true` говорит, что он есть, и путь не зависит от наличия файла.
    let path = paths::config_file(flags.config.as_deref(), env, |_| true)
        .unwrap_or_else(|| PathBuf::from(paths::DEFAULT_CONFIG));
    check_overwrite(&path, flags.force)?;
    let link = flags.link()?;
    let interactive = io::stdin().is_terminal() && io::stdout().is_terminal();
    let answers = if interactive {
        let mut dialog = Dialog {
            input: io::stdin().lock(),
            output: io::stdout().lock(),
            terminal: true,
        };
        ask_all(&mut dialog, &flags, link)?
    } else {
        from_flags(&flags, link)?
    };
    let backup = save(&path, &render(&answers), env)?;
    let mut out = io::stdout().lock();
    writeln!(out, "Готово: {}", path.display())?;
    if let Some(backup) = backup {
        writeln!(out, "Прежний файл сохранён: {}", backup.display())?;
    }
    if !interactive {
        writeln!(out, "{}", non_interactive_note(&answers, &flags))?;
    }
    writeln!(out, "{}", next_steps(Path::new(SYSTEMD_DIR).is_dir()))?;
    Ok(())
}

/// Без терминала мастер не задаёт вопросы: громко перечисляем выбранные значения
/// и подсказываем флаги, чтобы значения по умолчанию не стали неожиданностью.
fn non_interactive_note(answers: &Answers, flags: &Flags) -> String {
    let mut text = format!(
        "Без терминала выбрано: приложение {}, платформа {}, режим {}.",
        answers.app.key(),
        answers.platform.key(),
        answers.mode.key()
    );
    if flags.app.is_none() || flags.platform.is_none() || flags.mode.is_none() {
        text.push_str(
            "\n  Не указанные флагами значения взяты по умолчанию: happ, windows (для incy — android или desktop), \
             proxy. Укажите --app, --platform и --mode (для сервера обычно --mode gateway) или \
             запустите raycat init --force в терминале.",
        );
    }
    text
}

fn check_overwrite(path: &Path, force: bool) -> Result<()> {
    let exists = match fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => {
            return Err(error).with_context(|| format!("не удалось проверить {}", path.display()));
        }
    };
    if exists && !force {
        bail!(
            "Файл настроек уже есть: {}. Перезаписать: raycat init --force",
            path.display()
        );
    }
    Ok(())
}

fn next_steps(systemd: bool) -> String {
    let start = if systemd {
        "sudo systemctl start raycat"
    } else {
        "raycat daemon"
    };
    format!("Запустите: {start}\nПроверить: sudo raycat status")
}

fn from_flags(flags: &Flags, link: Option<String>) -> Result<Answers> {
    let Some(url) = link else {
        bail!(
            "без терминала не хватает ссылки: --subscription-file - (stdin) или --subscription-file ПУТЬ. \
             --subscription тоже работает, но ссылка видна в /proc. Справка: raycat init --help"
        );
    };
    let app = flags.app.unwrap_or(AppChoice::Happ);
    let platform = match app {
        AppChoice::Incy => flags.platform.unwrap_or(PlatformChoice::Android),
        AppChoice::Happ => flags.platform.unwrap_or(PlatformChoice::Windows),
    };
    ensure_platform(app, platform)?;
    Ok(Answers {
        url,
        app,
        platform,
        mode: flags.mode.unwrap_or(ModeChoice::Proxy),
    })
}

fn ask_all<R: BufRead, W: Write>(
    dialog: &mut Dialog<R, W>,
    flags: &Flags,
    link: Option<String>,
) -> Result<Answers> {
    let url = match link {
        Some(url) => url,
        None => dialog.ask_link()?,
    };
    let app = match flags.app {
        Some(app) => app,
        None => match dialog.choose(
            "Какое приложение указано у провайдера?",
            &APP_OPTIONS,
            0,
            None,
        )? {
            0 => AppChoice::Happ,
            _ => AppChoice::Incy,
        },
    };
    let platform = match (app, flags.platform) {
        (_, Some(platform)) => {
            ensure_platform(app, platform)?;
            platform
        }
        (AppChoice::Happ, None) => {
            match dialog.choose("Платформа:", &HAPP_PLATFORM_OPTIONS, 0, Some(PLATFORM_HINT))?
            {
                0 => PlatformChoice::Windows,
                _ => PlatformChoice::Android,
            }
        }
        (AppChoice::Incy, None) => {
            match dialog.choose("Платформа:", &INCY_PLATFORM_OPTIONS, 0, Some(PLATFORM_HINT))?
            {
                0 => PlatformChoice::Android,
                _ => PlatformChoice::Desktop,
            }
        }
    };
    let mode = match flags.mode {
        Some(mode) => mode,
        None => match dialog.choose("Режим:", &MODE_OPTIONS, 0, None)? {
            0 => ModeChoice::Proxy,
            1 => ModeChoice::Gateway,
            _ => ModeChoice::GatewayLan,
        },
    };
    Ok(Answers {
        url,
        app,
        platform,
        mode,
    })
}

/// Вопросы мастера. `terminal` — ввод с настоящего терминала: ссылку тогда не показываем.
struct Dialog<R, W> {
    input: R,
    output: W,
    terminal: bool,
}

impl<R: BufRead, W: Write> Dialog<R, W> {
    fn ask(&mut self, prompt: &str, secret: bool) -> Result<String> {
        write!(self.output, "{prompt}")?;
        self.output.flush()?;
        if secret {
            let text = self.read_secret()?;
            if self.terminal {
                writeln!(self.output)?;
            }
            return Ok(text);
        }
        let mut line = String::new();
        if self.input.read_line(&mut line)? == 0 {
            bail!("ввод закончился до ответа, настройки не записаны");
        }
        Ok(line)
    }

    /// Ссылка читается по байтам: на экран ничего не выводится. На настоящем терминале на
    /// время ввода выключаются построчный режим, эхо и сигналы; атрибуты вернутся при выходе.
    fn read_secret(&mut self) -> Result<String> {
        let _raw = if self.terminal {
            Some(RawInput::enable()?)
        } else {
            None
        };
        let mut hidden = Hidden::default();
        loop {
            let Some(byte) = self.input.fill_buf()?.first().copied() else {
                bail!("ввод закончился до ответа, настройки не записаны");
            };
            self.input.consume(1);
            match hidden.push(byte) {
                Step::Continue => {}
                Step::Finish => return Ok(hidden.text()),
                Step::Interrupt => return Err(Interrupted.into()),
            }
        }
    }

    fn ask_link(&mut self) -> Result<String> {
        loop {
            let url = self.ask("Ссылка подписки: ", true)?.trim().to_owned();
            match link_problem(&url) {
                None => {
                    writeln!(self.output, "Ссылка принята: {}", redact(&url))?;
                    return Ok(url);
                }
                Some(problem) => writeln!(self.output, "ошибка: {problem}")?,
            }
        }
    }

    /// Номер варианта с нуля. Пустой ответ — вариант по умолчанию.
    fn choose(
        &mut self,
        question: &str,
        options: &[&str],
        default: usize,
        hint: Option<&str>,
    ) -> Result<usize> {
        let mut line = question.to_owned();
        for (index, option) in options.iter().enumerate() {
            let mark = if index == default {
                " (по умолчанию)"
            } else {
                ""
            };
            line = format!("{line} [{}] {option}{mark}", index + 1);
        }
        writeln!(self.output, "{line}")?;
        if let Some(hint) = hint {
            writeln!(self.output, "  {hint}")?;
        }
        loop {
            let answer = self.ask(&format!("Номер [{}]: ", default + 1), false)?;
            match choice_index(&answer, options.len(), default) {
                Some(index) => return Ok(index),
                None => writeln!(self.output, "Введите номер от 1 до {}.", options.len())?,
            }
        }
    }
}

fn choice_index(answer: &str, count: usize, default: usize) -> Option<usize> {
    let answer = answer.trim();
    if answer.is_empty() {
        return Some(default);
    }
    let number: usize = answer.parse().ok()?;
    if (1..=count).contains(&number) {
        Some(number - 1)
    } else {
        None
    }
}

/// Неканонический режим без эха и сигналов на время ввода ссылки. Ctrl+C приходит байтом,
/// а не сигналом. Исходные атрибуты возвращаются в `Drop` при любом выходе из функции.
struct RawInput {
    original: libc::termios,
}

impl RawInput {
    fn enable() -> io::Result<Self> {
        let original = read_attributes()?;
        let mut raw = read_attributes()?;
        raw.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG);
        raw.c_cc[libc::VMIN] = 1;
        raw.c_cc[libc::VTIME] = 0;
        write_attributes(&raw)?;
        Ok(Self { original })
    }
}

impl Drop for RawInput {
    fn drop(&mut self) {
        let _ = write_attributes(&self.original);
    }
}

/// Что делает очередной байт ввода ссылки.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    Continue,
    Finish,
    Interrupt,
}

/// Ввод ссылки по байтам. Символы копятся как байты UTF-8, стирание удаляет целый символ.
#[derive(Debug, Default)]
struct Hidden {
    bytes: Vec<u8>,
}

impl Hidden {
    fn push(&mut self, byte: u8) -> Step {
        match byte {
            b'\r' | b'\n' => Step::Finish,
            CTRL_C => Step::Interrupt,
            CTRL_D if self.bytes.is_empty() => Step::Interrupt,
            BACKSPACE | DELETE => {
                self.delete_char();
                Step::Continue
            }
            0x00..=0x1f => Step::Continue,
            _ => {
                self.bytes.push(byte);
                Step::Continue
            }
        }
    }

    /// Начало последнего символа — последний байт, который не продолжение UTF-8.
    fn delete_char(&mut self) {
        if let Some(start) = self.bytes.iter().rposition(|byte| (byte & 0xC0) != 0x80) {
            self.bytes.truncate(start);
        }
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }
}

/// Ввод прерван Ctrl+C или Ctrl+D на пустой строке.
#[derive(Debug)]
struct Interrupted;

impl fmt::Display for Interrupted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("прервано")
    }
}

impl std::error::Error for Interrupted {}

#[allow(unsafe_code)]
fn read_attributes() -> io::Result<libc::termios> {
    // SAFETY: termios состоит из целых чисел, нулевые значения допустимы, tcgetattr её заполнит.
    let mut attributes: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: tcgetattr пишет только в переданную структуру для стандартного входа.
    if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &raw mut attributes) } == 0 {
        Ok(attributes)
    } else {
        Err(io::Error::last_os_error())
    }
}

#[allow(unsafe_code)]
fn write_attributes(attributes: &libc::termios) -> io::Result<()> {
    // SAFETY: tcsetattr только читает переданную структуру и меняет атрибуты стандартного входа.
    if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, attributes) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Пример с ответами мастера: меняются только строки ссылки, приложения, платформы и режима.
fn render(answers: &Answers) -> String {
    let mode = match answers.mode {
        ModeChoice::Proxy => "type = \"proxy\"",
        ModeChoice::Gateway => "type = \"gateway\"",
        ModeChoice::GatewayLan => "type = \"gateway\"\nlan = true",
    };
    let text = replace_line(
        TEMPLATE,
        &format!("url = \"{TEMPLATE_URL}\""),
        &format!("url = {}", toml_string(&answers.url)),
    );
    let text = replace_line(
        &text,
        "app = \"happ\"",
        &format!("app = \"{}\"", answers.app.key()),
    );
    let text = replace_line(
        &text,
        "platform = \"windows\"",
        &format!("platform = \"{}\"", answers.platform.key()),
    );
    replace_line(&text, "type = \"proxy\"", mode)
}

/// Заменяет строку целиком: она ищется между переводами строк, поэтому закомментированная
/// `# app = …` в примере не затрагивается.
fn replace_line(text: &str, line: &str, replacement: &str) -> String {
    text.replacen(&format!("\n{line}\n"), &format!("\n{replacement}\n"), 1)
}

fn toml_string(value: &str) -> String {
    let mut out = String::from("\"");
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => out = format!("{out}\\u{:04X}", u32::from(c)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Сохраняет файл и проверяет его загрузкой. Старый файл уходит в `.bak`; если новый не
/// прошёл проверку, старый остаётся на месте, а если его не было, новый не создаётся.
/// Для root чтение и запись идут без перехода по символическим ссылкам.
fn save(path: &Path, text: &str, env: &Env) -> Result<Option<PathBuf>> {
    save_with_root(path, text, env, paths::is_root())
}

fn save_with_root(path: &Path, text: &str, env: &Env, root: bool) -> Result<Option<PathBuf>> {
    let previous = read_existing(path, root)?;
    if let Err(error) = Config::from_toml_str_with_root(text, env, root) {
        if previous.is_some() {
            bail!("новые настройки не прошли проверку, прежний файл возвращён: {error}");
        }
        bail!("новые настройки не прошли проверку, файл не создан: {error}");
    }
    if !root
        && let Some(dir) = path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty() && !dir.exists())
    {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("не удалось создать каталог {}", dir.display()))?;
    }
    let backup = if let Some(bytes) = &previous {
        let backup = backup_path(path);
        raycat_config::write_private(&backup, bytes, root).map_err(|error| {
            anyhow!(
                "не удалось сохранить прежний файл {}: {error}",
                backup.display()
            )
        })?;
        Some(backup)
    } else {
        None
    };
    raycat_config::write_private(path, text.as_bytes(), root)
        .map_err(|error| anyhow!("не удалось записать {}: {error}", path.display()))?;
    Ok(backup)
}

fn read_existing(path: &Path, root: bool) -> Result<Option<Vec<u8>>> {
    match fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => bail!("не удалось прочитать {}: {error}", path.display()),
    }
    if root {
        let bytes = raycat_config::read_private(path, true, MAX_CONFIG_BYTES)
            .map_err(|message| anyhow!("{message}"))?;
        return Ok(Some(bytes));
    }
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => bail!("не удалось прочитать {}: {error}", path.display()),
    }
}

fn backup_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".bak");
    PathBuf::from(name)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;
    use crate::testing::TempDir;

    const URL: &str = "https://example.com/sub/abcd1234";

    fn answers(app: AppChoice, platform: PlatformChoice, mode: ModeChoice) -> Answers {
        Answers {
            url: URL.to_owned(),
            app,
            platform,
            mode,
        }
    }

    fn scripted(input: &str) -> Dialog<&[u8], Vec<u8>> {
        Dialog {
            input: input.as_bytes(),
            output: Vec::new(),
            terminal: false,
        }
    }

    fn output(dialog: Dialog<&[u8], Vec<u8>>) -> String {
        String::from_utf8(dialog.output).unwrap()
    }

    fn mode_of(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn matches(args: &[&str]) -> ArgMatches {
        let matches = cli::command()
            .try_get_matches_from(std::iter::once("raycat").chain(args.iter().copied()))
            .unwrap();
        matches.subcommand().unwrap().1.clone()
    }

    #[test]
    fn render_fills_the_example_with_the_answers() {
        let text = render(&answers(
            AppChoice::Incy,
            PlatformChoice::Android,
            ModeChoice::GatewayLan,
        ));
        assert!(text.starts_with("#:schema https://"));
        assert!(text.contains(&format!("\nurl = \"{URL}\"\n")));
        assert!(text.contains("\napp = \"incy\"\n"));
        assert!(text.contains("\nplatform = \"android\"\n"));
        assert!(text.contains("\ntype = \"gateway\"\nlan = true\n"));
        assert!(!text.contains("REPLACE-WITH-YOUR-LINK"));
    }

    #[test]
    fn the_template_with_the_example_answers_is_the_example() {
        let answers = Answers {
            url: TEMPLATE_URL.to_owned(),
            app: AppChoice::Happ,
            platform: PlatformChoice::Windows,
            mode: ModeChoice::Proxy,
        };
        assert_eq!(render(&answers), TEMPLATE);
    }

    #[test]
    fn every_replaced_line_occurs_once_in_the_example() {
        for line in [
            format!("url = \"{TEMPLATE_URL}\""),
            "app = \"happ\"".to_owned(),
            "platform = \"windows\"".to_owned(),
            "type = \"proxy\"".to_owned(),
        ] {
            assert_eq!(
                TEMPLATE.matches(&format!("\n{line}\n")).count(),
                1,
                "{line}"
            );
        }
    }

    #[test]
    fn gateway_modes_differ_only_by_lan() {
        let gateway = render(&answers(
            AppChoice::Happ,
            PlatformChoice::Windows,
            ModeChoice::Gateway,
        ));
        assert!(gateway.contains("\ntype = \"gateway\"\n"));
        assert!(!gateway.contains("\nlan = true\n"));
        let lan = render(&answers(
            AppChoice::Happ,
            PlatformChoice::Windows,
            ModeChoice::GatewayLan,
        ));
        assert!(lan.contains("\ntype = \"gateway\"\nlan = true\n"));
    }

    #[test]
    fn every_combination_loads_with_the_daemon_loader() {
        let temp = TempDir::new("init-combinations");
        let path = temp.path().join("config.toml");
        let pairs = [
            (AppChoice::Happ, PlatformChoice::Windows),
            (AppChoice::Happ, PlatformChoice::Android),
            (AppChoice::Incy, PlatformChoice::Android),
            (AppChoice::Incy, PlatformChoice::Desktop),
        ];
        for (app, platform) in pairs {
            for mode in [
                ModeChoice::Proxy,
                ModeChoice::Gateway,
                ModeChoice::GatewayLan,
            ] {
                fs::write(&path, render(&answers(app, platform, mode))).unwrap();
                Config::load(Some(&path), &Env::new(), false).unwrap();
            }
        }
    }

    #[test]
    fn toml_strings_escape_quotes_and_control_characters() {
        assert_eq!(toml_string("a\"b\\c"), r#""a\"b\\c""#);
        assert_eq!(toml_string("a\nb"), "\"a\\u000Ab\"");
    }

    #[test]
    fn link_question_uses_the_settings_rules() {
        assert_eq!(link_problem(URL), None);
        assert_eq!(link_problem("https://example.com/a\"b\\c"), None);
        assert_eq!(link_problem(""), Some("ссылка пустая (…)".to_owned()));
        assert!(
            link_problem("http://example.com/sub/abcd1234")
                .is_some_and(|problem| problem.contains("http небезопасен"))
        );
        assert!(
            link_problem("https://example.com/a\nb")
                .is_some_and(|problem| problem.contains("управляющие"))
        );
    }

    #[test]
    fn enter_takes_the_default_and_other_answers_are_checked() {
        assert_eq!(choice_index("", 2, 0), Some(0));
        assert_eq!(choice_index("  ", 3, 1), Some(1));
        assert_eq!(choice_index("2", 2, 0), Some(1));
        assert_eq!(choice_index("1", 2, 1), Some(0));
        assert_eq!(choice_index("0", 2, 0), None);
        assert_eq!(choice_index("3", 2, 0), None);
        assert_eq!(choice_index("x", 2, 0), None);
    }

    #[test]
    fn a_wrong_menu_answer_asks_again() {
        let mut dialog = scripted("9\n\n");
        let index = dialog.choose("Режим:", &MODE_OPTIONS, 0, None).unwrap();
        assert_eq!(index, 0);
        let text = output(dialog);
        assert!(text.contains("Введите номер от 1 до 3."));
        assert_eq!(text.matches("Номер [1]: ").count(), 2);
    }

    #[test]
    fn a_bad_link_asks_again_and_the_full_link_is_not_shown() {
        let mut dialog = scripted("нет ссылки\n\nhttps://example.com/sub/abcd1234\n");
        assert_eq!(dialog.ask_link().unwrap(), URL);
        let text = output(dialog);
        assert_eq!(text.matches("ошибка: ").count(), 2);
        assert!(text.contains("Ссылка принята: https://example.com/…1234"));
        assert!(!text.contains("sub/abcd1234"));
    }

    #[test]
    fn the_end_of_input_stops_the_link_question() {
        let mut dialog = scripted("");
        assert!(dialog.ask_link().is_err());
    }

    #[test]
    fn enter_on_every_question_gives_the_defaults() {
        let input = format!("{URL}\n\n\n\n");
        let mut dialog = scripted(&input);
        let answers = ask_all(&mut dialog, &Flags::default(), None).unwrap();
        assert_eq!(
            answers,
            self::answers(AppChoice::Happ, PlatformChoice::Windows, ModeChoice::Proxy)
        );
    }

    #[test]
    fn menus_follow_the_answers_and_incy_offers_desktop() {
        let mut dialog = scripted("2\n2\n3\n");
        let answers = ask_all(&mut dialog, &Flags::default(), Some(URL.to_owned())).unwrap();
        assert_eq!(
            answers,
            self::answers(
                AppChoice::Incy,
                PlatformChoice::Desktop,
                ModeChoice::GatewayLan
            )
        );
        let text = output(dialog);
        assert!(text.contains("Платформа:"), "{text}");
        assert!(text.contains("Desktop"), "{text}");

        let mut dialog = scripted("2\n\n\n");
        let answers = ask_all(&mut dialog, &Flags::default(), Some(URL.to_owned())).unwrap();
        assert_eq!(
            answers,
            self::answers(AppChoice::Incy, PlatformChoice::Android, ModeChoice::Proxy)
        );
    }

    #[test]
    fn flags_replace_their_questions() {
        let mut dialog = scripted("");
        let flags = Flags {
            app: Some(AppChoice::Incy),
            platform: Some(PlatformChoice::Android),
            mode: Some(ModeChoice::Gateway),
            ..Flags::default()
        };
        let answers = ask_all(&mut dialog, &flags, Some(URL.to_owned())).unwrap();
        assert_eq!(
            answers,
            self::answers(
                AppChoice::Incy,
                PlatformChoice::Android,
                ModeChoice::Gateway
            )
        );
    }

    #[test]
    fn lan_implies_gateway_and_conflicts_with_proxy() {
        assert_eq!(combine_mode(None, false).unwrap(), None);
        assert_eq!(
            combine_mode(None, true).unwrap(),
            Some(ModeChoice::GatewayLan)
        );
        assert_eq!(
            combine_mode(Some("proxy"), false).unwrap(),
            Some(ModeChoice::Proxy)
        );
        assert!(combine_mode(Some("proxy"), true).is_err());
        assert_eq!(
            combine_mode(Some("gateway"), false).unwrap(),
            Some(ModeChoice::Gateway)
        );
        assert_eq!(
            combine_mode(Some("gateway"), true).unwrap(),
            Some(ModeChoice::GatewayLan)
        );
    }

    #[test]
    fn incompatible_platforms_are_refused_at_the_flags() {
        for args in [
            &["init", "--app", "incy", "--platform", "windows"][..],
            &["init", "--app", "happ", "--platform", "desktop"][..],
        ] {
            let sub = matches(args);
            assert!(Flags::from_matches(&sub).is_err(), "{args:?}");
        }
        let sub = matches(&["init", "--app", "incy", "--platform", "desktop"]);
        let flags = Flags::from_matches(&sub).unwrap();
        assert_eq!(flags.platform, Some(PlatformChoice::Desktop));
    }

    #[test]
    fn a_lone_platform_is_checked_after_the_default_app() {
        let sub = matches(&["init", "--platform", "desktop"]);
        let flags = Flags::from_matches(&sub).unwrap();
        let error = from_flags(&flags, Some(URL.to_owned()))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("для happ доступны платформы windows и android"),
            "{error}"
        );

        let sub = matches(&["init", "--platform", "windows"]);
        let flags = Flags::from_matches(&sub).unwrap();
        let answers = from_flags(&flags, Some(URL.to_owned())).unwrap();
        assert_eq!(answers.platform, PlatformChoice::Windows);
    }

    #[test]
    fn without_a_terminal_the_platform_must_match_the_app() {
        for (app, platform, message) in [
            (
                AppChoice::Incy,
                PlatformChoice::Windows,
                "для incy доступны платформы android и desktop",
            ),
            (
                AppChoice::Happ,
                PlatformChoice::Desktop,
                "для happ доступны платформы windows и android",
            ),
        ] {
            let flags = Flags {
                app: Some(app),
                platform: Some(platform),
                ..Flags::default()
            };
            let error = from_flags(&flags, Some(URL.to_owned()))
                .unwrap_err()
                .to_string();
            assert!(error.contains(message), "{error}");
        }
    }

    #[test]
    fn ask_all_checks_the_platform_against_the_chosen_app() {
        let flags = Flags {
            platform: Some(PlatformChoice::Desktop),
            ..Flags::default()
        };
        let mut dialog = scripted("1\n");
        let error = ask_all(&mut dialog, &flags, Some(URL.to_owned()))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("для happ доступны платформы windows и android"),
            "{error}"
        );
        let text = output(dialog);
        assert!(!text.contains("Режим:"), "{text}");

        let mut dialog = scripted("2\n1\n");
        let answers = ask_all(&mut dialog, &flags, Some(URL.to_owned())).unwrap();
        assert_eq!(
            answers,
            self::answers(AppChoice::Incy, PlatformChoice::Desktop, ModeChoice::Proxy)
        );

        let flags = Flags {
            app: Some(AppChoice::Incy),
            platform: Some(PlatformChoice::Windows),
            ..Flags::default()
        };
        let mut dialog = scripted("");
        let error = ask_all(&mut dialog, &flags, Some(URL.to_owned()))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("для incy доступны платформы android и desktop"),
            "{error}"
        );
        assert!(!output(dialog).contains("Режим:"));
    }

    #[test]
    fn the_subscription_flag_warns_about_proc_and_the_file_does_not() {
        let flags = Flags {
            subscription: Some(URL.to_owned()),
            ..Flags::default()
        };
        let warning = flags.argv_warning().unwrap();
        assert!(warning.contains("/proc/"));
        assert!(warning.contains("--subscription-file -"));

        let flags = Flags {
            subscription_file: Some(PathBuf::from("-")),
            ..Flags::default()
        };
        assert_eq!(flags.argv_warning(), None);
    }

    #[test]
    fn a_dangling_symlink_counts_as_existing_for_the_force_check() {
        let temp = TempDir::new("init-dangling-check");
        let link = temp.path().join("config.toml");
        std::os::unix::fs::symlink(temp.path().join("missing.toml"), &link).unwrap();
        let error = check_overwrite(&link, false).unwrap_err().to_string();
        assert!(error.contains("уже есть"), "{error}");
        assert!(check_overwrite(&link, true).is_ok());
    }

    #[test]
    fn the_link_file_is_bounded() {
        let temp = TempDir::new("init-link");
        let path = temp.path().join("link");
        fs::write(&path, format!(" {URL}\n")).unwrap();
        assert_eq!(read_link_file(&path, false).unwrap().trim(), URL);

        fs::write(&path, "x".repeat(MAX_LINK_FILE_BYTES + 1)).unwrap();
        assert!(read_link_file(&path, false).is_err());
    }

    #[test]
    fn root_link_file_rejects_symlinks_and_unsafe_modes() {
        let temp = TempDir::new("init-link-root");
        let dir = temp.path().join("etc");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let target = dir.join("link");
        fs::write(&target, URL).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read_link_file(&target, true).unwrap(), URL);

        let link = dir.join("link-symlink");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let error = read_link_file(&link, true).unwrap_err().to_string();
        assert!(error.contains("ссылк"), "{error}");
        assert_eq!(read_link_file(&link, false).unwrap(), URL);

        let dangling = dir.join("link-dangling");
        std::os::unix::fs::symlink(dir.join("missing"), &dangling).unwrap();
        let error = read_link_file(&dangling, true).unwrap_err().to_string();
        assert!(error.contains("ссылк"), "{error}");

        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
        let error = read_link_file(&target, true).unwrap_err().to_string();
        assert!(error.contains("0600"), "{error}");
    }

    #[test]
    fn without_a_terminal_the_link_flag_is_required() {
        let error = from_flags(&Flags::default(), None).unwrap_err();
        assert!(error.to_string().contains("--subscription"), "{error}");
    }

    #[test]
    fn without_a_terminal_the_other_values_default() {
        let answers = from_flags(&Flags::default(), Some(URL.to_owned())).unwrap();
        assert_eq!(
            answers,
            self::answers(AppChoice::Happ, PlatformChoice::Windows, ModeChoice::Proxy)
        );
        let flags = Flags {
            app: Some(AppChoice::Incy),
            ..Flags::default()
        };
        let answers = from_flags(&flags, Some(URL.to_owned())).unwrap();
        assert_eq!(answers.platform, PlatformChoice::Android);
        let flags = Flags {
            app: Some(AppChoice::Incy),
            platform: Some(PlatformChoice::Desktop),
            ..Flags::default()
        };
        let answers = from_flags(&flags, Some(URL.to_owned())).unwrap();
        assert_eq!(answers.platform, PlatformChoice::Desktop);
    }

    #[test]
    fn without_a_terminal_the_chosen_values_and_a_hint_are_printed() {
        let flags = Flags::default();
        let answers = from_flags(&flags, Some(URL.to_owned())).unwrap();
        let note = non_interactive_note(&answers, &flags);
        assert!(note.contains("приложение happ"), "{note}");
        assert!(note.contains("платформа windows"), "{note}");
        assert!(note.contains("режим proxy"), "{note}");
        assert!(note.contains("--mode gateway"), "{note}");

        let flags = Flags {
            app: Some(AppChoice::Incy),
            mode: Some(ModeChoice::Gateway),
            ..Flags::default()
        };
        let answers = from_flags(&flags, Some(URL.to_owned())).unwrap();
        let note = non_interactive_note(&answers, &flags);
        assert!(note.contains("приложение incy"), "{note}");
        assert!(note.contains("платформа android"), "{note}");
        assert!(note.contains("режим gateway"), "{note}");
        assert!(note.contains("--platform"), "{note}");

        let flags = Flags {
            subscription_file: Some(PathBuf::from("-")),
            app: Some(AppChoice::Happ),
            platform: Some(PlatformChoice::Windows),
            mode: Some(ModeChoice::Proxy),
            ..Flags::default()
        };
        let answers = from_flags(&flags, Some(URL.to_owned())).unwrap();
        let note = non_interactive_note(&answers, &flags);
        assert!(!note.contains("по умолчанию"), "{note}");
    }

    #[test]
    fn an_existing_file_needs_force() {
        let temp = TempDir::new("init-refuse");
        let path = temp.path().join("config.toml");
        assert!(check_overwrite(&path, false).is_ok());
        fs::write(&path, "x").unwrap();
        let error = check_overwrite(&path, false).unwrap_err().to_string();
        assert!(error.contains("raycat init --force"), "{error}");
        assert!(check_overwrite(&path, true).is_ok());
    }

    #[test]
    fn root_init_refuses_symlinked_config_backup_and_dangling_links() {
        let temp = TempDir::new("init-root-links");
        let dir = temp.path().join("etc");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let text = render(&answers(
            AppChoice::Happ,
            PlatformChoice::Windows,
            ModeChoice::Proxy,
        ));

        let real = dir.join("real.toml");
        fs::write(&real, "old\n").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.join("config.toml");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let error = save_with_root(&link, &text, &Env::new(), true)
            .unwrap_err()
            .to_string();
        assert!(error.contains("ссылк"), "{error}");
        assert_eq!(fs::read_to_string(&real).unwrap(), "old\n");

        let dangling = dir.join("dangling.toml");
        let missing = dir.join("missing.toml");
        std::os::unix::fs::symlink(&missing, &dangling).unwrap();
        let error = save_with_root(&dangling, &text, &Env::new(), true)
            .unwrap_err()
            .to_string();
        assert!(error.contains("ссылк"), "{error}");
        assert!(!missing.exists());
        assert!(
            fs::symlink_metadata(&dangling)
                .unwrap()
                .file_type()
                .is_symlink()
        );

        let config = dir.join("config2.toml");
        fs::write(&config, "old\n").unwrap();
        fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
        let victim = dir.join("victim");
        fs::write(&victim, "victim\n").unwrap();
        fs::set_permissions(&victim, fs::Permissions::from_mode(0o600)).unwrap();
        let backup = dir.join("config2.toml.bak");
        std::os::unix::fs::symlink(&victim, &backup).unwrap();
        let error = save_with_root(&config, &text, &Env::new(), true)
            .unwrap_err()
            .to_string();
        assert!(error.contains("ссылк"), "{error}");
        assert_eq!(fs::read_to_string(&victim).unwrap(), "victim\n");
        assert_eq!(fs::read_to_string(&config).unwrap(), "old\n");
    }

    #[test]
    fn user_init_preserves_symlink_and_refuses_dangling_target() {
        let temp = TempDir::new("init-user-links");
        let dir = temp.path().join("config");
        fs::create_dir(&dir).unwrap();
        let text = render(&answers(
            AppChoice::Happ,
            PlatformChoice::Windows,
            ModeChoice::Proxy,
        ));
        let real = dir.join("real.toml");
        fs::write(&real, "old\n").unwrap();
        let link = dir.join("config.toml");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let backup = save_with_root(&link, &text, &Env::new(), false).unwrap();
        assert!(backup.is_some());
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&real).unwrap(), text);
        assert_eq!(fs::read_to_string(backup.unwrap()).unwrap(), "old\n");

        let dangling = dir.join("dangling.toml");
        let missing = dir.join("missing.toml");
        std::os::unix::fs::symlink(&missing, &dangling).unwrap();
        let error = save_with_root(&dangling, &text, &Env::new(), false)
            .unwrap_err()
            .to_string();
        assert!(error.contains("не удалось записать"), "{error}");
        assert!(!missing.exists());
        assert!(
            fs::symlink_metadata(&dangling)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn root_init_refuses_a_symlinked_subscription_file() {
        let temp = TempDir::new("init-root-link-flag");
        let dir = temp.path().join("etc");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let target = dir.join("link");
        fs::write(&target, URL).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.join("link-symlink");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let error = read_link_file(&link, true).unwrap_err().to_string();
        assert!(error.contains("ссылк"), "{error}");
        assert_eq!(read_link_file(&link, false).unwrap(), URL);
    }

    #[test]
    fn root_init_creates_private_config_and_backup() {
        let temp = TempDir::new("init-root-write");
        let dir = temp.path().join("etc");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.join("config.toml");
        let text = render(&answers(
            AppChoice::Happ,
            PlatformChoice::Windows,
            ModeChoice::Proxy,
        ));
        assert_eq!(
            save_with_root(&path, &text, &Env::new(), true).unwrap(),
            None
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
        assert_eq!(mode_of(&path), 0o600);

        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let other = render(&answers(
            AppChoice::Incy,
            PlatformChoice::Desktop,
            ModeChoice::Gateway,
        ));
        let backup = save_with_root(&path, &other, &Env::new(), true)
            .unwrap()
            .unwrap();
        assert_eq!(fs::read_to_string(&backup).unwrap(), text);
        assert_eq!(mode_of(&backup), 0o600);
        assert_eq!(fs::read_to_string(&path).unwrap(), other);
        assert_eq!(mode_of(&path), 0o600);
    }

    #[test]
    fn a_new_file_is_private_and_its_directory_too() {
        let temp = TempDir::new("init-save");
        let path = temp.path().join("etc/config.toml");
        let text = render(&answers(
            AppChoice::Happ,
            PlatformChoice::Windows,
            ModeChoice::Proxy,
        ));
        assert_eq!(save(&path, &text, &Env::new()).unwrap(), None);
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
        assert_eq!(mode_of(&path), 0o600);
        assert_eq!(mode_of(path.parent().unwrap()), 0o700);
    }

    #[test]
    fn force_keeps_the_old_file_as_a_private_backup() {
        let temp = TempDir::new("init-backup");
        let path = temp.path().join("config.toml");
        fs::write(&path, "old\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let text = render(&answers(
            AppChoice::Happ,
            PlatformChoice::Windows,
            ModeChoice::Proxy,
        ));
        let backup = save(&path, &text, &Env::new()).unwrap().unwrap();
        assert_eq!(backup, temp.path().join("config.toml.bak"));
        assert_eq!(fs::read_to_string(&backup).unwrap(), "old\n");
        assert_eq!(mode_of(&backup), 0o600);
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn a_file_that_fails_the_check_is_not_kept() {
        let temp = TempDir::new("init-invalid");
        let path = temp.path().join("config.toml");
        assert!(save(&path, "[[subscription]]\n", &Env::new()).is_err());
        assert!(!path.exists());

        let text = render(&answers(
            AppChoice::Happ,
            PlatformChoice::Windows,
            ModeChoice::Proxy,
        ));
        fs::write(&path, &text).unwrap();
        assert!(save(&path, "не TOML {", &Env::new()).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
        assert!(!temp.path().join("config.toml.bak").exists());
    }

    fn feed(hidden: &mut Hidden, bytes: &[u8]) -> Step {
        let mut last = Step::Continue;
        for &byte in bytes {
            last = hidden.push(byte);
            if last != Step::Continue {
                break;
            }
        }
        last
    }

    #[test]
    fn enter_ends_the_link_on_cr_or_lf() {
        let mut hidden = Hidden::default();
        assert_eq!(feed(&mut hidden, b"abc"), Step::Continue);
        assert_eq!(hidden.text(), "abc");
        assert_eq!(feed(&mut hidden, b"\r"), Step::Finish);
        assert_eq!(feed(&mut Hidden::default(), b"\n"), Step::Finish);
    }

    #[test]
    fn backspace_removes_a_whole_cyrillic_letter() {
        let mut hidden = Hidden::default();
        feed(&mut hidden, "аб".as_bytes());
        feed(&mut hidden, &[DELETE]);
        assert_eq!(hidden.text(), "а");
        feed(&mut hidden, &[BACKSPACE]);
        assert_eq!(hidden.text(), "");
        feed(&mut hidden, &[DELETE]);
        assert_eq!(hidden.text(), "");
    }

    #[test]
    fn ctrl_c_interrupts_at_any_point() {
        assert_eq!(feed(&mut Hidden::default(), &[CTRL_C]), Step::Interrupt);
        let mut hidden = Hidden::default();
        feed(&mut hidden, b"https://");
        assert_eq!(feed(&mut hidden, &[CTRL_C]), Step::Interrupt);
    }

    #[test]
    fn ctrl_d_interrupts_only_on_an_empty_line() {
        assert_eq!(feed(&mut Hidden::default(), &[CTRL_D]), Step::Interrupt);
        let mut hidden = Hidden::default();
        feed(&mut hidden, b"a");
        assert_eq!(feed(&mut hidden, &[CTRL_D]), Step::Continue);
        assert_eq!(hidden.text(), "a");
    }

    #[test]
    fn other_control_bytes_are_ignored() {
        let mut hidden = Hidden::default();
        assert_eq!(feed(&mut hidden, &[0x01, 0x07, 0x09, 0x1b]), Step::Continue);
        feed(&mut hidden, b"x");
        assert_eq!(hidden.text(), "x");
    }

    #[test]
    fn utf8_text_comes_back_intact() {
        let mut hidden = Hidden::default();
        feed(&mut hidden, "ссылка/ü".as_bytes());
        assert_eq!(hidden.text(), "ссылка/ü");
    }

    #[test]
    fn backspace_in_the_link_question_edits_the_input() {
        let input = format!("ab\u{7f}\u{7f}{URL}\n");
        let mut dialog = scripted(&input);
        assert_eq!(dialog.ask_link().unwrap(), URL);
    }

    #[test]
    fn ctrl_c_in_the_link_question_is_an_interruption() {
        let mut dialog = scripted("ab\u{3}\n");
        let error = dialog.ask_link().unwrap_err();
        assert!(error.is::<Interrupted>());
    }

    #[test]
    fn next_steps_follow_the_init_system() {
        assert!(next_steps(true).contains("Запустите: sudo systemctl start raycat"));
        assert!(next_steps(false).contains("Запустите: raycat daemon"));
        assert!(next_steps(false).contains("Проверить: sudo raycat status"));
    }
}
