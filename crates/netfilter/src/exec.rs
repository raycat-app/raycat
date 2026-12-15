use std::io::{ErrorKind, Read, Write};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

const MAX_STDOUT: u64 = 256 * 1024;
const MAX_STDERR: usize = 400;
const MAX_STDERR_READ: u64 = 1600;
/// `nft` и `ip` не должны вешать демон: зависшая команда убивается.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
/// Общий срок операции по умолчанию для публичных функций без явного дедлайна.
pub(crate) const OPERATION_TIMEOUT: Duration = Duration::from_secs(30);
const POLL_INTERVAL: Duration = Duration::from_millis(10);
/// Сколько ждать освобождения процесса и потоков чтения после kill/выхода команды.
/// Потомки могут держать каналы открытыми бесконечно, поэтому join ограничен.
const CLEANUP_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Output {
    pub(crate) success: bool,
    pub(crate) stdout: String,
    /// Очищена от управляющих символов и обрезана: попадает в сообщения об ошибках.
    pub(crate) stderr: String,
}

/// Запуск внешних команд; подменяется в тестах.
pub(crate) trait Executor {
    /// `Err` только если команду не удалось запустить; ненулевой код возврата —
    /// обычный `Output` с `success == false`.
    fn run(&self, program: &str, args: &[&str], stdin: Option<&str>) -> Result<Output>;

    /// Как [`Executor::run`], но с абсолютным дедлайном операции: команда не может
    /// пережить его, а последовательность команд делит один срок.
    fn run_until(
        &self,
        program: &str,
        args: &[&str],
        stdin: Option<&str>,
        deadline: Instant,
    ) -> Result<Output> {
        let _ = deadline;
        self.run(program, args, stdin)
    }
}

pub(crate) struct System;

impl Executor for System {
    fn run(&self, program: &str, args: &[&str], stdin: Option<&str>) -> Result<Output> {
        self.run_until(program, args, stdin, Instant::now() + COMMAND_TIMEOUT)
    }

    fn run_until(
        &self,
        program: &str,
        args: &[&str],
        stdin: Option<&str>,
        deadline: Instant,
    ) -> Result<Output> {
        let started = Instant::now();
        if started >= deadline {
            bail!("команда `{program}` не запущена: истёк срок операции");
        }
        let command_deadline = deadline.min(started + COMMAND_TIMEOUT);
        let timeout = command_deadline.saturating_duration_since(started);
        let mut child = Command::new(program)
            .args(args)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| {
                format!(
                    "не удалось запустить `{program}`: установлен ли он и есть ли доступ к PATH"
                )
            })?;

        // Ввод пишется в отдельном потоке: команда может писать в stdout, пока мы
        // ещё не дочитали, и обе стороны упрутся в буфер канала.
        let writer = match (stdin, child.stdin.take()) {
            (Some(text), Some(mut pipe)) => {
                let text = text.to_owned();
                Some(thread::spawn(move || pipe.write_all(text.as_bytes())))
            }
            _ => None,
        };
        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let (stdout_reader, stdout_data) = spawn_reader(stdout_pipe, MAX_STDOUT);
        let (stderr_reader, stderr_data) = spawn_reader(stderr_pipe, MAX_STDERR_READ);
        let status = match wait_until(&mut child, program, command_deadline, timeout) {
            Ok(status) => status,
            Err(error) => {
                // Читателей не ждём: у команды могли остаться потомки с теми же каналами,
                // и join снова сделал бы ожидание неограниченным.
                drop(writer);
                drop(stdout_reader);
                drop(stderr_reader);
                return Err(error);
            }
        };
        let cleanup_deadline = deadline.min(Instant::now() + CLEANUP_TIMEOUT);
        if let Some(Err(error)) = join_until(writer, cleanup_deadline)
            && error.kind() != ErrorKind::BrokenPipe
        {
            return Err(error).with_context(|| format!("передача ввода в `{program}`"));
        }
        let _ = join_until(Some(stdout_reader), cleanup_deadline);
        let _ = join_until(Some(stderr_reader), cleanup_deadline);
        let stdout = stdout_data
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let stderr = stderr_data
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        Ok(Output {
            success: status.success(),
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stderr: sanitize(&String::from_utf8_lossy(&stderr)),
        })
    }
}

/// Оборачивает исполнителя общим дедлайном операции: каждая следующая команда
/// получает оставшееся время, а не новый отдельный срок.
pub(crate) struct Until<'a> {
    inner: &'a dyn Executor,
    deadline: Instant,
}

impl<'a> Until<'a> {
    pub(crate) fn new(inner: &'a dyn Executor, deadline: Instant) -> Self {
        Self { inner, deadline }
    }
}

impl Executor for Until<'_> {
    fn run(&self, program: &str, args: &[&str], stdin: Option<&str>) -> Result<Output> {
        self.inner.run_until(program, args, stdin, self.deadline)
    }
}

/// Ждёт завершения не дольше `timeout`; по истечении убивает процесс и возвращает
/// ошибку. Без этого `nft` или `ip`, застрявшие на блокировке ядра, остановили бы
/// единственный поток демона.
#[cfg(test)]
fn wait_with_timeout(child: &mut Child, program: &str, timeout: Duration) -> Result<ExitStatus> {
    wait_until(child, program, Instant::now() + timeout, timeout)
}

fn wait_until(
    child: &mut Child,
    program: &str,
    deadline: Instant,
    timeout: Duration,
) -> Result<ExitStatus> {
    loop {
        if let Some(status) = child
            .try_wait()
            .with_context(|| format!("ожидание `{program}`"))?
        {
            return Ok(status);
        }
        let now = Instant::now();
        if now >= deadline {
            let _ = child.kill();
            reap_until(child, Instant::now() + CLEANUP_TIMEOUT);
            bail!(
                "команда `{program}` не завершилась за {} с и была остановлена",
                timeout.as_secs()
            );
        }
        let pause = POLL_INTERVAL.min(deadline.saturating_duration_since(now));
        thread::sleep(pause);
    }
}

/// Забирает завершившийся процесс после kill, но не дольше дедлайна: `wait()`
/// может зависнуть, если процесс застрял в ядре.
fn reap_until(child: &mut Child, deadline: Instant) {
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => {}
        }
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        thread::sleep(POLL_INTERVAL.min(deadline.saturating_duration_since(now)));
    }
}

/// Присоединяет поток-читатель/писатель, не дольше дедлайна. Если поток всё ещё
/// жив (потомок команды держит канал), он остаётся отсоединённым.
fn join_until<T: Send + 'static>(
    handle: Option<thread::JoinHandle<T>>,
    deadline: Instant,
) -> Option<T> {
    let handle = handle?;
    while !handle.is_finished() {
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        thread::sleep(POLL_INTERVAL.min(deadline.saturating_duration_since(now)));
    }
    handle.join().ok()
}

/// Читает канал в общий буфер: даже если потомок команды держит трубу открытой
/// и reader-поток не завершился к дедлайну, уже прочитанные байты не теряются.
fn spawn_reader(
    pipe: Option<impl Read + Send + 'static>,
    limit: u64,
) -> (thread::JoinHandle<()>, Arc<Mutex<Vec<u8>>>) {
    let data = Arc::new(Mutex::new(Vec::new()));
    let target = Arc::clone(&data);
    let handle = thread::spawn(move || {
        if let Some(pipe) = pipe {
            let mut limited = pipe.take(limit);
            let mut buffer = [0u8; 4096];
            loop {
                match limited.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => target
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .extend_from_slice(&buffer[..read]),
                    Err(error) if error.kind() == ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            // Остаток отбрасываем, чтобы команда не блокировалась на записи.
            let _ = std::io::copy(&mut limited.into_inner(), &mut std::io::sink());
        }
    });
    (handle, data)
}

/// Оставляет печатные символы в одну строку и не больше `MAX_STDERR` знаков.
pub(crate) fn sanitize(text: &str) -> String {
    let flat: String = text
        .trim()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let mut out = String::new();
    let mut last_space = false;
    for c in flat.chars() {
        if c == ' ' {
            if last_space {
                continue;
            }
            last_space = true;
        } else {
            last_space = false;
        }
        out.push(c);
    }
    if out.chars().count() > MAX_STDERR {
        out = out.chars().take(MAX_STDERR).collect();
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_flattens_and_truncates() {
        assert_eq!(
            sanitize("  Error: bad\n\tline  two\r\n"),
            "Error: bad line two"
        );
        assert_eq!(sanitize("a\u{1b}[31mred"), "a [31mred");
        let long = "x".repeat(1000);
        let cut = sanitize(&long);
        assert_eq!(cut.chars().count(), MAX_STDERR + 1);
        assert!(cut.ends_with('…'));
    }

    #[test]
    fn missing_program_is_reported_in_russian() {
        let error = System
            .run("raycat-no-such-program", &[], None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("не удалось запустить"), "{error}");
    }

    #[test]
    fn a_command_that_finishes_is_read_normally() {
        let output = System
            .run("sh", &["-c", "printf ok; printf err >&2"], None)
            .unwrap();
        assert!(output.success);
        assert_eq!(output.stdout, "ok");
        assert_eq!(output.stderr, "err");
    }

    #[test]
    fn a_hanging_command_is_killed_and_reported() {
        let mut child = Command::new("sh")
            .args(["-c", "sleep 30"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let started = Instant::now();
        let error = wait_with_timeout(&mut child, "sh", Duration::from_millis(100))
            .unwrap_err()
            .to_string();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(error.contains("не завершилась за"), "{error}");
        assert!(child.try_wait().unwrap().is_some(), "процесс не убит");
    }

    #[test]
    fn an_operation_deadline_is_shared_and_covers_the_command() {
        let expired = Instant::now()
            .checked_sub(Duration::from_millis(1))
            .unwrap();
        let error = System
            .run_until("sh", &["-c", "printf never"], None, expired)
            .unwrap_err()
            .to_string();
        assert!(error.contains("истёк срок операции"), "{error}");

        let started = Instant::now();
        let error = System
            .run_until(
                "sh",
                &["-c", "sleep 30"],
                None,
                Instant::now() + Duration::from_millis(150),
            )
            .unwrap_err()
            .to_string();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(error.contains("не завершилась за"), "{error}");
    }

    #[test]
    fn a_descendant_holding_the_pipe_does_not_block_output_join() {
        let started = Instant::now();
        let output = System
            .run("sh", &["-c", "sleep 2 & printf ok"], None)
            .unwrap();
        assert_eq!(output.stdout, "ok");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "ожидание потомка с трубой не ограничено: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn join_until_gives_up_at_the_deadline() {
        let handle = thread::spawn(|| {
            thread::sleep(Duration::from_secs(5));
            1
        });
        let started = Instant::now();
        assert_eq!(
            join_until(Some(handle), Instant::now() + Duration::from_millis(50)),
            None
        );
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
