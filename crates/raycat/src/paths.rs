//! Где лежат настройки и состояние.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use raycat_config::Env;

const CONFIG_VAR: &str = "RAYCAT_CONFIG";
const STATE_VAR: &str = "RAYCAT_STATE_DIR";
pub(crate) const DEFAULT_CONFIG: &str = "/etc/raycat/config.toml";
const ROOT_STATE_DIR: &str = "/var/lib/raycat";
const SOCKET_VAR: &str = "RAYCAT_SOCKET";
const ROOT_SOCKET: &str = "/run/raycat/raycat.sock";
const IMAGE_SOCKET: &str = "/var/lib/raycat/raycat.sock";
/// Имя сокета API xray рядом с сокетом демона: тот же каталог, те же права.
const XRAY_API_SOCKET: &str = "xray-api.sock";
/// Где клиент ищет демона, если его собственный путь не существует.
const FALLBACK_SOCKETS: [&str; 2] = [ROOT_SOCKET, IMAGE_SOCKET];

pub(crate) fn environment() -> Env {
    std::env::vars_os()
        .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
        .collect()
}

/// Пустая переменная считается незаданной.
fn set<'a>(env: &'a Env, key: &str) -> Option<&'a str> {
    env.get(key)
        .map(String::as_str)
        .filter(|value| !value.is_empty())
}

/// Файл настроек: `--config`, затем `RAYCAT_CONFIG`, затем файл по умолчанию, если
/// он есть. `None` — настройки целиком из окружения (контейнер без файла).
pub(crate) fn config_file(
    explicit: Option<&Path>,
    env: &Env,
    exists: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return Some(path.to_path_buf());
    }
    if let Some(path) = set(env, CONFIG_VAR) {
        return Some(PathBuf::from(path));
    }
    let default = Path::new(DEFAULT_CONFIG);
    exists(default).then(|| default.to_path_buf())
}

/// `RAYCAT_STATE_DIR`, иначе `/var/lib/raycat` для root, иначе
/// `$XDG_STATE_HOME/raycat` или `~/.local/state/raycat`.
pub(crate) fn state_dir(env: &Env, root: bool) -> Result<PathBuf> {
    if let Some(dir) = set(env, STATE_VAR) {
        return Ok(PathBuf::from(dir));
    }
    if root {
        return Ok(PathBuf::from(ROOT_STATE_DIR));
    }
    if let Some(dir) = set(env, "XDG_STATE_HOME")
        && Path::new(dir).is_absolute()
    {
        return Ok(Path::new(dir).join("raycat"));
    }
    if let Some(home) = set(env, "HOME") {
        return Ok(Path::new(home).join(".local/state/raycat"));
    }
    bail!("не удалось выбрать каталог состояния: задайте {STATE_VAR}")
}

/// Файл блокировки правил перехвата. Для root сначала пробуем общий
/// `/run/raycat/netfilter.lock`: так два демона с разными state dir в одном netns
/// видят друг друга. В Docker `/run` часто только для чтения, поэтому запасной
/// вариант — каталог состояния.
pub(crate) fn netfilter_lock(env: &Env, root: bool) -> PathBuf {
    if root && Path::new("/run/raycat").is_dir() {
        return PathBuf::from(ROOT_SOCKET).with_file_name("netfilter.lock");
    }
    state_dir(env, root).map_or_else(
        |_| PathBuf::from(ROOT_SOCKET).with_file_name("netfilter.lock"),
        |dir| dir.join("netfilter.lock"),
    )
}

/// Сокет API: `RAYCAT_SOCKET`, иначе `/run/raycat/raycat.sock` для root, иначе
/// `$XDG_RUNTIME_DIR/raycat.sock`, а без него — `raycat.sock` в каталоге состояния.
pub(crate) fn socket_path(env: &Env, root: bool, state: &Path) -> PathBuf {
    if let Some(path) = set(env, SOCKET_VAR) {
        return PathBuf::from(path);
    }
    if root {
        return PathBuf::from(ROOT_SOCKET);
    }
    if let Some(dir) = set(env, "XDG_RUNTIME_DIR")
        && Path::new(dir).is_absolute()
    {
        return Path::new(dir).join("raycat.sock");
    }
    state.join("raycat.sock")
}

/// Сокет API xray: рядом с сокетом демона. Для службы от root это
/// `/run/raycat/xray-api.sock` (каталог `RuntimeDirectory` с правами 0700), в образе
/// Docker — рядом с `RAYCAT_SOCKET`, то есть на записываемом томе состояния.
pub(crate) fn xray_api_socket(socket: &Path) -> PathBuf {
    let path = socket.with_file_name(XRAY_API_SOCKET);
    // Xray отличает Unix-сокет от TCP-адреса по ведущему `/`, поэтому путь к нему
    // всегда абсолютный: RAYCAT_SOCKET и RAYCAT_STATE_DIR могут быть относительными.
    std::path::absolute(&path).unwrap_or(path)
}

/// Что известно о пути сокета. `Denied`: путь внутри каталога, который этот пользователь
/// открыть не может (служба от root держит `/run/raycat` с правами 0700).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Presence {
    Present,
    Absent,
    Denied,
}

fn presence(path: &Path) -> Presence {
    match fs::metadata(path) {
        Ok(_) => Presence::Present,
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => Presence::Denied,
        Err(_) => Presence::Absent,
    }
}

/// Сокет для клиентских команд. `RAYCAT_SOCKET` задан: только он. Иначе первый
/// существующий из: путь, который выбрал бы демон, затем служба от root, затем образ Docker.
/// Если ни один не найден, но какой-то закрыт правами, возвращается он: подключение к нему
/// скажет «нет доступа», а не «не запущен».
pub(crate) fn client_socket(env: &Env, root: bool) -> Result<PathBuf> {
    client_socket_where(env, root, presence)
}

fn client_socket_where(
    env: &Env,
    root: bool,
    probe: impl Fn(&Path) -> Presence,
) -> Result<PathBuf> {
    let own = own_socket(env, root);
    if set(env, SOCKET_VAR).is_some() {
        return own;
    }
    let candidates = own
        .iter()
        .cloned()
        .chain(FALLBACK_SOCKETS.into_iter().map(PathBuf::from));
    let mut denied = None;
    for path in candidates {
        match probe(&path) {
            Presence::Present => return Ok(path),
            Presence::Denied => denied = denied.or(Some(path)),
            Presence::Absent => {}
        }
    }
    denied.map_or(own, Ok)
}

/// Путь, который выбрал бы демон. Без каталога состояния годится, только если
/// сокет лежит вне него.
fn own_socket(env: &Env, root: bool) -> Result<PathBuf> {
    match state_dir(env, root) {
        Ok(state) => Ok(socket_path(env, root, &state)),
        Err(error) => {
            let path = socket_path(env, root, Path::new(""));
            if path
                .parent()
                .is_some_and(|parent| !parent.as_os_str().is_empty())
            {
                Ok(path)
            } else {
                Err(error)
            }
        }
    }
}

#[allow(unsafe_code)]
pub(crate) fn euid() -> u32 {
    // SAFETY: geteuid не принимает аргументов и не может завершиться ошибкой.
    unsafe { libc::geteuid() }
}

pub(crate) fn is_root() -> bool {
    euid() == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Env {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn explicit_config_wins() {
        let env = env(&[("RAYCAT_CONFIG", "/from/env.toml")]);
        let path = config_file(Some(Path::new("/from/flag.toml")), &env, |_| true);
        assert_eq!(path, Some(PathBuf::from("/from/flag.toml")));
    }

    #[test]
    fn environment_config_comes_next() {
        let env = env(&[("RAYCAT_CONFIG", "/from/env.toml")]);
        let path = config_file(None, &env, |_| true);
        assert_eq!(path, Some(PathBuf::from("/from/env.toml")));
    }

    #[test]
    fn default_config_is_used_only_when_it_exists() {
        let path = config_file(None, &env(&[]), |path| path == Path::new(DEFAULT_CONFIG));
        assert_eq!(path, Some(PathBuf::from("/etc/raycat/config.toml")));
        assert_eq!(config_file(None, &env(&[]), |_| false), None);
    }

    #[test]
    fn an_empty_variable_is_the_same_as_none() {
        let env = env(&[("RAYCAT_CONFIG", "")]);
        assert_eq!(config_file(None, &env, |_| false), None);
    }

    #[test]
    fn state_dir_prefers_the_variable() {
        let env = env(&[("RAYCAT_STATE_DIR", "/data"), ("HOME", "/home/u")]);
        assert_eq!(state_dir(&env, true).unwrap(), PathBuf::from("/data"));
        assert_eq!(state_dir(&env, false).unwrap(), PathBuf::from("/data"));
    }

    #[test]
    fn root_uses_var_lib() {
        let env = env(&[("HOME", "/root"), ("XDG_STATE_HOME", "/x")]);
        assert_eq!(
            state_dir(&env, true).unwrap(),
            PathBuf::from("/var/lib/raycat")
        );
    }

    #[test]
    fn a_user_follows_xdg_then_home() {
        let xdg = env(&[("XDG_STATE_HOME", "/xdg/state"), ("HOME", "/home/u")]);
        assert_eq!(
            state_dir(&xdg, false).unwrap(),
            PathBuf::from("/xdg/state/raycat")
        );
        let home = env(&[("HOME", "/home/u")]);
        assert_eq!(
            state_dir(&home, false).unwrap(),
            PathBuf::from("/home/u/.local/state/raycat")
        );
        let relative = env(&[("XDG_STATE_HOME", "relative"), ("HOME", "/home/u")]);
        assert_eq!(
            state_dir(&relative, false).unwrap(),
            PathBuf::from("/home/u/.local/state/raycat")
        );
    }

    #[test]
    fn the_socket_path_follows_the_variable_then_the_user() {
        let state = Path::new("/state");
        let explicit = env(&[
            ("RAYCAT_SOCKET", "/tmp/x.sock"),
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
        ]);
        assert_eq!(
            socket_path(&explicit, true, state),
            PathBuf::from("/tmp/x.sock")
        );
        assert_eq!(
            socket_path(&env(&[]), true, state),
            PathBuf::from("/run/raycat/raycat.sock")
        );
        let xdg = env(&[("XDG_RUNTIME_DIR", "/run/user/1000")]);
        assert_eq!(
            socket_path(&xdg, false, state),
            PathBuf::from("/run/user/1000/raycat.sock")
        );
        let relative = env(&[("XDG_RUNTIME_DIR", "run")]);
        assert_eq!(
            socket_path(&relative, false, state),
            PathBuf::from("/state/raycat.sock")
        );
        assert_eq!(
            socket_path(&env(&[]), false, state),
            PathBuf::from("/state/raycat.sock")
        );
    }

    #[test]
    fn the_xray_api_socket_lives_next_to_the_daemon_socket() {
        assert_eq!(
            xray_api_socket(Path::new("/run/raycat/raycat.sock")),
            PathBuf::from("/run/raycat/xray-api.sock")
        );
        assert_eq!(
            xray_api_socket(Path::new("/var/lib/raycat/raycat.sock")),
            PathBuf::from("/var/lib/raycat/xray-api.sock")
        );
        assert_eq!(
            xray_api_socket(Path::new("/tmp/work/raycat.sock")),
            PathBuf::from("/tmp/work/xray-api.sock")
        );
        let relative = xray_api_socket(Path::new("state/raycat.sock"));
        assert!(relative.is_absolute());
        assert!(relative.ends_with("xray-api.sock"));
    }

    fn at(state: Presence, list: &'static [&'static str]) -> impl Fn(&Path) -> Presence + Copy {
        move |path| {
            if list.iter().any(|item| path == Path::new(*item)) {
                state
            } else {
                Presence::Absent
            }
        }
    }

    fn present(list: &'static [&'static str]) -> impl Fn(&Path) -> Presence + Copy {
        at(Presence::Present, list)
    }

    #[test]
    fn the_client_needs_a_state_dir_only_when_the_socket_is_there() {
        let nothing = present(&[]);
        let explicit = env(&[("RAYCAT_SOCKET", "/tmp/x.sock")]);
        assert_eq!(
            client_socket_where(&explicit, false, nothing).unwrap(),
            PathBuf::from("/tmp/x.sock")
        );
        let xdg = env(&[("XDG_RUNTIME_DIR", "/run/user/1000")]);
        assert_eq!(
            client_socket_where(&xdg, false, nothing).unwrap(),
            PathBuf::from("/run/user/1000/raycat.sock")
        );
        assert_eq!(
            client_socket_where(&env(&[]), true, nothing).unwrap(),
            PathBuf::from("/run/raycat/raycat.sock")
        );
        let error = client_socket_where(&env(&[]), false, nothing).unwrap_err();
        assert!(error.to_string().contains("RAYCAT_STATE_DIR"));
    }

    #[test]
    fn an_explicit_socket_is_the_only_one_tried() {
        let explicit = env(&[("RAYCAT_SOCKET", "/tmp/x.sock")]);
        let path = client_socket_where(&explicit, false, present(&[ROOT_SOCKET])).unwrap();
        assert_eq!(path, PathBuf::from("/tmp/x.sock"));
    }

    #[test]
    fn the_own_socket_wins_when_it_exists() {
        let xdg = env(&[("XDG_RUNTIME_DIR", "/run/user/1000")]);
        let all = &["/run/user/1000/raycat.sock", ROOT_SOCKET, IMAGE_SOCKET];
        let path = client_socket_where(&xdg, false, present(all)).unwrap();
        assert_eq!(path, PathBuf::from("/run/user/1000/raycat.sock"));
    }

    #[test]
    fn a_user_finds_the_service_socket_when_its_own_is_missing() {
        let xdg = env(&[("XDG_RUNTIME_DIR", "/run/user/1000")]);
        let path = client_socket_where(&xdg, false, present(&[ROOT_SOCKET])).unwrap();
        assert_eq!(path, PathBuf::from(ROOT_SOCKET));
    }

    #[test]
    fn the_service_socket_beats_the_image_one() {
        let xdg = env(&[("XDG_RUNTIME_DIR", "/run/user/1000")]);
        let both = &[IMAGE_SOCKET, ROOT_SOCKET];
        let path = client_socket_where(&xdg, false, present(both)).unwrap();
        assert_eq!(path, PathBuf::from(ROOT_SOCKET));
    }

    #[test]
    fn the_image_socket_is_the_last_resort() {
        let xdg = env(&[("XDG_RUNTIME_DIR", "/run/user/1000")]);
        let path = client_socket_where(&xdg, false, present(&[IMAGE_SOCKET])).unwrap();
        assert_eq!(path, PathBuf::from(IMAGE_SOCKET));
    }

    #[test]
    fn without_a_state_dir_the_service_socket_is_still_found() {
        let path = client_socket_where(&env(&[]), false, present(&[ROOT_SOCKET])).unwrap();
        assert_eq!(path, PathBuf::from(ROOT_SOCKET));
    }

    #[test]
    fn without_any_socket_the_own_path_is_named() {
        let xdg = env(&[("XDG_RUNTIME_DIR", "/run/user/1000")]);
        let path = client_socket_where(&xdg, false, present(&[])).unwrap();
        assert_eq!(path, PathBuf::from("/run/user/1000/raycat.sock"));
    }

    #[test]
    fn a_closed_service_directory_is_chosen_so_the_client_reports_no_access() {
        let xdg = env(&[("XDG_RUNTIME_DIR", "/run/user/1000")]);
        let closed = at(Presence::Denied, &[ROOT_SOCKET]);
        let path = client_socket_where(&xdg, false, closed).unwrap();
        assert_eq!(path, PathBuf::from(ROOT_SOCKET));
    }

    #[test]
    fn a_closed_own_socket_is_kept_when_nothing_else_is_found() {
        let xdg = env(&[("XDG_RUNTIME_DIR", "/run/user/1000")]);
        let closed = at(Presence::Denied, &["/run/user/1000/raycat.sock"]);
        let path = client_socket_where(&xdg, false, closed).unwrap();
        assert_eq!(path, PathBuf::from("/run/user/1000/raycat.sock"));
    }

    #[test]
    fn a_present_socket_beats_a_closed_one() {
        let xdg = env(&[("XDG_RUNTIME_DIR", "/run/user/1000")]);
        let probe = |path: &Path| match path.to_str() {
            Some(ROOT_SOCKET) => Presence::Denied,
            Some(IMAGE_SOCKET) => Presence::Present,
            _ => Presence::Absent,
        };
        let path = client_socket_where(&xdg, false, probe).unwrap();
        assert_eq!(path, PathBuf::from(IMAGE_SOCKET));
    }

    #[test]
    fn without_any_hint_the_error_names_the_variable() {
        let error = state_dir(&env(&[]), false).unwrap_err();
        assert!(error.to_string().contains("RAYCAT_STATE_DIR"));
    }
}
