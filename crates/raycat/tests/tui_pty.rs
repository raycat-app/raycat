//! Дымовые проверки запуска TUI.
//!
//! Запуск бинарника под `script` проверяет то, что не видно модульным тестам:
//! переход в raw-режим, чтение клавиатуры отдельным потоком, `select!` и возврат
//! termios при выходе по клавише и по сигналу. Без `script` (util-linux) этот тест
//! пропускается: интерактивный терминал в CI не требуется. Отдельная проверка
//! убеждается, что без терминала TUI сразу отказывает, а не ждёт ввода.
#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(20);

/// Оболочка внутри pty: снимает termios до и после TUI и возвращает код выхода.
const WRAP_KEY: &str = r#"#!/bin/sh
set -u
before=$(stty -g) || exit 3
"$RAYCAT_BIN" tui
status=$?
after=$(stty -g) || exit 4
[ "$before" = "$after" ] || exit 5
exit "$status"
"#;

/// То же, но TUI идёт фоном: тест должен дождаться raw-режима и послать сигнал.
const WRAP_SIGNAL: &str = r#"#!/bin/sh
set -u
before=$(stty -g) || exit 3
"$RAYCAT_BIN" tui </dev/tty &
pid=$!
printf '%s\n' "$pid" > "$PIDFILE"
i=0
while [ "$i" -lt 100 ]; do
  if stty -a 2>/dev/null | grep -q -- '-icanon'; then
    break
  fi
  sleep 0.05
  i=$((i + 1))
done
[ "$i" -lt 100 ] || exit 6
printf 'ready\n' > "$READYFILE"
wait "$pid"
status=$?
after=$(stty -g) || exit 4
[ "$before" = "$after" ] || exit 5
exit "$status"
"#;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "raycat-tui-{}-{}-{label}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        assert!(
            fs::create_dir_all(&path).is_ok(),
            "не удалось создать временный каталог {}",
            path.display()
        );
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn tui_refuses_a_non_interactive_terminal() {
    let output = Command::new(env!("CARGO_BIN_EXE_raycat"))
        .arg("tui")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_remove("RAYCAT_CONFIG")
        .output();
    let Ok(output) = output else {
        panic!("не удалось запустить raycat tui");
    };
    assert_eq!(output.status.code(), Some(1));
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("интерактивном терминале"),
        "неожиданная ошибка: {error}"
    );
}

#[test]
fn tui_reads_q_and_restores_the_terminal() {
    if !script_available() {
        return;
    }
    let dir = TempDir::new("key");
    let wrapper = dir.path().join("run.sh");
    write_wrapper(&wrapper, WRAP_KEY);
    let typescript = dir.path().join("typescript");
    let mut child = script(&wrapper, &typescript, Stdio::piped());
    if let Some(mut stdin) = child.stdin.take() {
        let _ = std::io::Write::write_all(&mut stdin, b"q\n");
    }
    let status = wait(&mut child, TIMEOUT);
    assert_success(status, &typescript);
}

#[test]
fn tui_restores_the_terminal_on_termination_signals() {
    if !script_available() {
        return;
    }
    for signal in ["TERM", "HUP"] {
        let dir = TempDir::new(signal);
        let wrapper = dir.path().join("run.sh");
        write_wrapper(&wrapper, WRAP_SIGNAL);
        let typescript = dir.path().join("typescript");
        let pidfile = dir.path().join("pid");
        let ready = dir.path().join("ready");
        let mut child = script_with_env(
            &wrapper,
            &typescript,
            Stdio::null(),
            &[("PIDFILE", &pidfile), ("READYFILE", &ready)],
        );
        let Some(pid) = wait_for_pid(&mut child, &pidfile, &ready) else {
            let _ = child.kill();
            let status = child.wait();
            panic!(
                "TUI не перешёл в raw-режим ({signal}): {status:?}\n{}",
                transcript(&typescript)
            );
        };
        let killed = Command::new("kill")
            .arg(format!("-{signal}"))
            .arg(pid.to_string())
            .status();
        assert!(
            killed.is_ok_and(|status| status.success()),
            "kill -{signal}"
        );
        let status = wait(&mut child, TIMEOUT);
        assert_success(status, &typescript);
    }
}

fn script_available() -> bool {
    Command::new("script")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn write_wrapper(path: &Path, text: &str) {
    assert!(
        fs::write(path, text).is_ok(),
        "не удалось записать {}",
        path.display()
    );
    assert!(
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).is_ok(),
        "не удалось сделать исполняемым {}",
        path.display()
    );
}

fn script(wrapper: &Path, typescript: &Path, stdin: Stdio) -> Child {
    script_with_env(wrapper, typescript, stdin, &[])
}

/// `script` даёт дочернему процессу pty; `-e` возвращает его код выхода.
fn script_with_env(
    wrapper: &Path,
    typescript: &Path,
    stdin: Stdio,
    envs: &[(&str, &Path)],
) -> Child {
    let bin = env!("CARGO_BIN_EXE_raycat");
    let mut command = Command::new("script");
    command
        .arg("-q")
        .arg("-e")
        .arg("-c")
        .arg("exec sh \"$WRAPPER\"")
        .arg(typescript)
        .stdin(stdin)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env("WRAPPER", wrapper)
        .env("RAYCAT_BIN", bin)
        .env("TERM", "xterm-256color")
        .env("HOME", wrapper.parent().unwrap_or(Path::new("/tmp")))
        .env_remove("RAYCAT_CONFIG");
    if let Some(dir) = wrapper.parent() {
        command
            .env("RAYCAT_SOCKET", dir.join("raycat.sock"))
            .env("RAYCAT_STATE_DIR", dir.join("state"))
            .env("XDG_CONFIG_HOME", dir.join("config"))
            .env("XDG_STATE_HOME", dir.join("state"));
    }
    for (name, value) in envs {
        command.env(name, value);
    }
    match command.spawn() {
        Ok(child) => child,
        Err(error) => panic!("не удалось запустить script: {error}"),
    }
}

fn wait_for_pid(child: &mut Child, pidfile: &Path, ready: &Path) -> Option<u32> {
    let deadline = Instant::now() + TIMEOUT;
    while Instant::now() < deadline {
        if ready.exists()
            && let Ok(text) = fs::read_to_string(pidfile)
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            return Some(pid);
        }
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return None,
            Ok(None) => thread::sleep(Duration::from_millis(20)),
        }
    }
    None
}

fn wait(child: &mut Child, limit: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Err(_) => return None,
        }
    }
}

fn transcript(typescript: &Path) -> String {
    fs::read_to_string(typescript).unwrap_or_else(|_| "<нет вывода>".to_owned())
}

fn assert_success(status: Option<ExitStatus>, typescript: &Path) {
    assert!(
        status.is_some_and(|status| status.success()),
        "TUI завершился с кодом {status:?}; вывод:\n{}",
        transcript(typescript)
    );
}
