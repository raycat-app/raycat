mod api;
mod cli;
mod client;
mod commands;
mod ctl;
mod daemon;
mod doctor;
mod gateway;
mod init;
mod log;
mod manual;
mod names;
mod paths;
mod plan;
mod render;
mod route;
mod schedule;
mod selection;
mod speedtest;
mod store;
mod term;
#[cfg(test)]
mod testing;
mod tui;
mod tuning;
mod updater;
mod util;
mod xray;

use std::io::{self, Write as _};
use std::path::Path;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::ArgMatches;
use raycat_config::Config;

use store::Store;

/// Номер выпуска: его вычисляет CI и передаёт сборке (`RAYCAT_RELEASE_VERSION`), без CI —
/// версия из Cargo.toml. Один номер для `--version`, API, журнала и User-Agent.
const VERSION: &str = env!("RAYCAT_RELEASE");

fn main() -> ExitCode {
    let matches = match cli::command().try_get_matches() {
        Ok(matches) => matches,
        Err(error) => return parse_failed(&error),
    };
    let result = run(&matches);
    log::flush();
    match result {
        Ok(code) => code,
        Err(error) => {
            let _ = writeln!(io::stderr(), "ошибка: {}", error_text(&error));
            ExitCode::FAILURE
        }
    }
}

/// Текст ошибки верхнего уровня: ссылки подписки (в том числе внутри других
/// ошибок) скрываются до замены управляющих символов.
fn error_text(error: &anyhow::Error) -> String {
    util::scrub(&format!("{error:#}"), &[])
}

/// Ошибки разбора аргументов выходят с кодом 2, как у clap. Частые виды печатаются по-русски,
/// справка и версия (и редкие виды ошибок) остаются за clap.
fn parse_failed(error: &clap::Error) -> ExitCode {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    match cli::parse_error_text(error, &args) {
        Some(text) => {
            let _ = writeln!(io::stderr(), "{text}");
            ExitCode::from(2)
        }
        None => error.exit(),
    }
}

/// Куда попадает команда верхнего уровня. Тест перебирает все команды clap и требует маршрут у каждой.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    /// Разговор с запущенным демоном через `ctl::run`.
    Ctl,
    Health,
    Tui,
    Init,
    Config,
    Completions,
    Man,
    Cleanup,
    Help,
    /// Диагностика без загрузки настроек заранее: работает и с битым файлом.
    Doctor,
    /// Объяснение маршрута: настройки читает сам, заранее их не загружаем.
    Explain,
    /// Нужны загруженный файл настроек и стор.
    Settings,
}

fn route(name: &str) -> Option<Route> {
    Some(match name {
        "status" | "nodes" | "use" | "update" | "reload" | "speedtest" | "events" => Route::Ctl,
        "health" => Route::Health,
        "tui" => Route::Tui,
        "init" => Route::Init,
        "doctor" => Route::Doctor,
        "route" => Route::Explain,
        "config" => Route::Config,
        "completions" => Route::Completions,
        "man" => Route::Man,
        "netfilter" => Route::Cleanup,
        "help" => Route::Help,
        "daemon" | "check" | "fetch" | "identity" => Route::Settings,
        _ => return None,
    })
}

fn run(matches: &ArgMatches) -> Result<ExitCode> {
    let (name, sub) = matches.subcommand().context("не указана команда")?;
    let env = paths::environment();
    let kind = route(name).with_context(|| format!("неизвестная команда {name}"))?;
    match kind {
        Route::Ctl => {
            ctl::run(name, sub, &env)?;
            return Ok(ExitCode::SUCCESS);
        }
        Route::Health => {
            ctl::health(&env)?;
            return Ok(ExitCode::SUCCESS);
        }
        Route::Tui => {
            tui::run(&env)?;
            return Ok(ExitCode::SUCCESS);
        }
        Route::Init => {
            init::run(sub, &env)?;
            return Ok(ExitCode::SUCCESS);
        }
        Route::Doctor => {
            let ok = doctor::run(sub, &env)?;
            return Ok(if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            });
        }
        Route::Explain => {
            route::run(sub, &env)?;
            return Ok(ExitCode::SUCCESS);
        }
        Route::Config => {
            commands::show_config(sub, &env)?;
            return Ok(ExitCode::SUCCESS);
        }
        Route::Completions => {
            manual::completions(sub)?;
            return Ok(ExitCode::SUCCESS);
        }
        Route::Man => {
            manual::man()?;
            return Ok(ExitCode::SUCCESS);
        }
        Route::Cleanup => {
            commands::netfilter_cleanup(sub, &env)?;
            return Ok(ExitCode::SUCCESS);
        }
        Route::Help => {
            cli::show_help(sub)?;
            return Ok(ExitCode::SUCCESS);
        }
        Route::Settings => {}
    }
    let file = paths::config_file(
        cli::config_path(sub).map(std::path::PathBuf::as_path),
        &env,
        Path::exists,
    );
    let config = Config::load(file.as_deref(), &env, paths::is_root())?;
    log::init(config.log.level.into());
    let store = Store::open(paths::state_dir(&env, paths::is_root())?)?;
    let socket = paths::socket_path(&env, paths::is_root(), store.root());
    match name {
        "daemon" => {
            let file = daemon::ConfigFile {
                path: cli::config_path(sub).cloned(),
                env: env.clone(),
                root: paths::is_root(),
            };
            daemon::run(config, file, store, socket)?;
        }
        "check" => commands::check(&config, &store, &paths::xray_api_socket(&socket))?,
        "fetch" => {
            let subscription = sub
                .get_one::<String>("subscription")
                .context("не указана подписка")?;
            commands::fetch(&config, &store, subscription)?;
        }
        "identity" => commands::identity(&config, &store)?,
        other => bail!("неизвестная команда {other}"),
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_command_has_a_route() {
        for sub in cli::command().get_subcommands() {
            let name = sub.get_name();
            assert!(route(name).is_some(), "{name}");
        }
    }

    #[test]
    fn reload_goes_to_the_daemon() {
        assert_eq!(route("reload"), Some(Route::Ctl));
    }

    #[test]
    fn doctor_and_route_have_their_own_paths_before_loading_settings() {
        assert_eq!(route("doctor"), Some(Route::Doctor));
        assert_eq!(route("route"), Some(Route::Explain));
        assert_eq!(route("daemon"), Some(Route::Settings));
    }

    #[test]
    fn top_level_errors_hide_links_and_controls() {
        let error = anyhow::anyhow!("ошибка https://sub.example.com/SECRET1234 \n\u{1b}[31mхвост");
        let text = error_text(&error);
        assert_eq!(text, "ошибка <ссылка скрыта>   [31mхвост");
        assert!(!text.contains("SECRET1234") && !text.contains('\x1b') && !text.contains('\n'));
    }
}
