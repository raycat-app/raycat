//! `raycat tui`: полноэкранный интерфейс поверх API демона. Он ничего не меняет
//! в демоне сам: закрепление и обновление подписок идут через те же вызовы, что и у
//! команд CLI. Вид интерфейса хранится в его собственном файле настроек.
//!
//! Состояние (`app`) отделено от отрисовки (`view`) и от связи с демоном (`link`):
//! ожидание идёт в одном `select!` по клавишам, мыши, сообщениям связи и таймеру, поэтому
//! без событий интерфейс не потребляет процессор.

mod app;
mod canvas;
mod link;
mod pages;
mod prefs;
mod view;

use std::io::{self, IsTerminal as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event as TermEvent, MouseEventKind,
};
use ratatui::crossterm::execute;
use raycat_config::Env;
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::{Notify, mpsc};
use tokio::task::AbortHandle;
use tokio::time::{MissedTickBehavior, interval};

use self::app::{App, Effect, Msg};
use self::canvas::{Colors, Palette, light_background};
use self::link::Timing;
use self::prefs::{ColorMode, Prefs};
use crate::client::Client;
use crate::paths;
use crate::term::Term;
use crate::util::now_unix;

const INPUT_POLL: Duration = Duration::from_millis(250);
const TICK: Duration = Duration::from_secs(1);
const QUEUE: usize = 64;

/// Что нужно интерфейсу от окружения, кроме сокета.
struct Setup {
    file: Option<PathBuf>,
    prefs: Prefs,
    prefs_warning: Option<String>,
    settings: String,
    /// Цвета по настройке и возможностям терминала.
    colors: Colors,
    /// Светлый фон терминала для ANSI-16 палитры.
    light_background: bool,
    /// Что даёт `auto`: при смене строки «Цвета» окружение заново не спрашиваем.
    auto_colors: Colors,
    color_allowed: bool,
}

pub(crate) fn run(env: &Env) -> Result<()> {
    if !(io::stdin().is_terminal() && io::stdout().is_terminal()) {
        bail!(
            "tui работает только в интерактивном терминале; для скриптов есть команды status, nodes, update и events с ключом --json"
        );
    }
    let socket = paths::client_socket(env, paths::is_root())?;
    let file = prefs::path(env);
    let loaded = file.as_deref().map_or_else(
        || prefs::Loaded {
            prefs: Prefs::default(),
            warning: None,
        },
        prefs::load_with_warning,
    );
    let prefs = loaded.prefs;
    let color_allowed = Term::detect(env).color();
    let auto_colors = Colors::resolve(ColorMode::Auto, color_allowed, env);
    let colors = Colors::resolve(prefs.colors, color_allowed, env);
    let settings = paths::config_file(None, env, Path::exists).map_or_else(
        || paths::DEFAULT_CONFIG.to_owned(),
        |path| path.display().to_string(),
    );
    let setup = Setup {
        file,
        prefs,
        prefs_warning: loaded.warning,
        settings,
        colors,
        light_background: light_background(env),
        auto_colors,
        color_allowed,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("не удалось запустить среду выполнения")?;
    runtime.block_on(session(socket, setup))
}

/// Полноэкранный режим: мышь и терминал возвращаются в обычное состояние при любом
/// выходе, включая ошибку; при панике мышь выключает обработчик, поставленный здесь.
struct Screen {
    terminal: DefaultTerminal,
}

impl Screen {
    fn open() -> Result<Self> {
        let terminal = ratatui::try_init()
            .inspect_err(|_| {
                let _ = ratatui::try_restore();
            })
            .context("не удалось перейти в полноэкранный режим")?;
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = execute!(io::stdout(), DisableMouseCapture);
            previous(info);
        }));
        // Без мыши интерфейс работает и с клавиатуры, поэтому ошибку не показываем.
        let _ = execute!(io::stdout(), EnableMouseCapture);
        Ok(Self { terminal })
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), DisableMouseCapture);
        let _ = ratatui::try_restore();
    }
}

/// Сигналы завершения: в режиме raw Ctrl+C приходит клавишей, а `kill` и закрытие
/// терминала — сигналами, и экран нужно вернуть и в этих случаях.
struct Signals {
    terminate: Signal,
    hangup: Signal,
    interrupt: Signal,
}

impl Signals {
    fn new() -> Result<Self> {
        let open = |kind| signal(kind).context("не удалось подписаться на сигналы завершения");
        Ok(Self {
            terminate: open(SignalKind::terminate())?,
            hangup: open(SignalKind::hangup())?,
            interrupt: open(SignalKind::interrupt())?,
        })
    }

    async fn recv(&mut self) {
        tokio::select! {
            _ = self.terminate.recv() => {}
            _ = self.hangup.recv() => {}
            _ = self.interrupt.recv() => {}
        }
    }
}

/// Читает события терминала в отдельном потоке: чтение блокирующее, а поток
/// просыпается раз в `INPUT_POLL`, чтобы заметить, что интерфейс закрылся.
fn spawn_input() -> Result<mpsc::Receiver<io::Result<TermEvent>>> {
    let (sender, receiver) = mpsc::channel(QUEUE);
    thread::Builder::new()
        .name("raycat-tui-input".to_owned())
        .spawn(move || read_input(&sender))
        .context("не удалось запустить чтение клавиатуры")?;
    Ok(receiver)
}

/// Движение мыши приходит из-за 1003h и не должно будить интерфейс и вызывать
/// перерисовку: клики и колесо обрабатываются, а Moved и Drag отбрасываются здесь же.
fn is_pointer_noise(event: &TermEvent) -> bool {
    matches!(
        event,
        TermEvent::Mouse(mouse)
            if matches!(mouse.kind, MouseEventKind::Moved | MouseEventKind::Drag(_))
    )
}

fn read_input(sender: &mpsc::Sender<io::Result<TermEvent>>) {
    loop {
        match event::poll(INPUT_POLL) {
            Ok(true) => {
                let item = event::read();
                if let Ok(term_event) = &item
                    && is_pointer_noise(term_event)
                {
                    continue;
                }
                let failed = item.is_err();
                if sender.blocking_send(item).is_err() || failed {
                    return;
                }
            }
            Ok(false) => {
                if sender.is_closed() {
                    return;
                }
            }
            Err(error) => {
                let _ = sender.blocking_send(Err(error));
                return;
            }
        }
    }
}

enum Wake {
    Input(Option<io::Result<TermEvent>>),
    Message(Option<Msg>),
    Tick,
    Quit,
}

/// Выполняет действия пользователя в отдельных задачах: обновление подписок
/// долгое, и интерфейс не должен ждать его.
struct Runner {
    client: Arc<Client>,
    inbox: mpsc::Sender<Msg>,
    refresh: Arc<Notify>,
    file: Option<PathBuf>,
    /// Идущий тест скорости: отмена обрывает запрос к демону.
    speed: Option<AbortHandle>,
}

impl Runner {
    fn dispatch(&mut self, effect: Effect) {
        match effect {
            Effect::SpeedTest(node) => self.speedtest(node),
            Effect::CancelSpeedTest => {
                if let Some(handle) = self.speed.take() {
                    handle.abort();
                }
                let client = Arc::clone(&self.client);
                tokio::spawn(async move {
                    let _ = client.speedtest_cancel().await;
                });
            }
            effect => self.run(effect),
        }
    }

    fn run(&self, effect: Effect) {
        let client = Arc::clone(&self.client);
        let inbox = self.inbox.clone();
        let refresh = Arc::clone(&self.refresh);
        let file = self.file.clone();
        tokio::spawn(async move {
            refresh.notify_one();
            let msg = link::perform(&client, effect, file.as_deref()).await;
            let _ = inbox.send(msg).await;
            refresh.notify_one();
        });
    }

    /// Пока тест идёт, раз в секунду приходит его ход; итог — отдельным сообщением.
    fn speedtest(&mut self, node: Option<String>) {
        let client = Arc::clone(&self.client);
        let inbox = self.inbox.clone();
        let task = tokio::spawn(async move {
            let mut ticks = interval(TICK);
            let test = link::speedtest(&client, node);
            tokio::pin!(test);
            let msg = loop {
                tokio::select! {
                    msg = &mut test => break msg,
                    _ = ticks.tick() => {
                        let progress = client.speedtest_progress().await.ok().flatten();
                        if inbox.send(Msg::SpeedProgress(progress)).await.is_err() {
                            return;
                        }
                    }
                }
            };
            let _ = inbox.send(msg).await;
        });
        self.speed = Some(task.abort_handle());
    }
}

async fn session(socket: PathBuf, setup: Setup) -> Result<()> {
    let client = Arc::new(Client::new(socket));
    let (inbox, mut messages) = mpsc::channel::<Msg>(QUEUE);
    let refresh = Arc::new(Notify::new());
    let mut signals = Signals::new()?;
    let mut keys = spawn_input()?;
    let mut screen = Screen::open()?;
    let _link = link::spawn(
        Arc::clone(&client),
        inbox.clone(),
        Arc::clone(&refresh),
        Timing::default(),
    );
    let prefs_path = setup.file.as_deref().map_or_else(
        || "~/.config/raycat/tui.toml".to_owned(),
        |path| path.display().to_string(),
    );
    let mut runner = Runner {
        client,
        inbox,
        refresh,
        file: setup.file,
        speed: None,
    };
    let mut ticks = interval(TICK);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut app = App::new(now_unix());
    app.names = setup.prefs.names;
    app.filters.hidden = setup.prefs.hidden;
    app.color_mode = setup.prefs.colors;
    app.color_depth = setup.colors;
    app.light_background = setup.light_background;
    app.color_auto = setup.auto_colors;
    app.color_allowed = setup.color_allowed;
    app.settings_path = setup.settings;
    app.prefs_path = prefs_path;
    if let Some(warning) = setup.prefs_warning {
        app.startup_warning(&warning);
    }
    while !app.quit {
        let palette = Palette::with_light(app.color_depth, app.light_background);
        screen
            .terminal
            .draw(|frame| view::draw(frame, &mut app, palette))
            .context("не удалось перерисовать экран")?;
        let wake = tokio::select! {
            input = keys.recv() => Wake::Input(input),
            msg = messages.recv() => Wake::Message(msg),
            _ = ticks.tick() => Wake::Tick,
            () = signals.recv() => Wake::Quit,
        };
        app.set_now(now_unix());
        match wake {
            Wake::Input(Some(Ok(event))) => {
                let effect = match event {
                    TermEvent::Key(key) => app.handle_key(key),
                    TermEvent::Mouse(mouse) => app.handle_mouse(mouse, Instant::now()),
                    _ => None,
                };
                if let Some(effect) = effect {
                    runner.dispatch(effect);
                }
            }
            Wake::Input(Some(Err(error))) => bail!("не удалось прочитать ввод: {error}"),
            Wake::Input(None) => bail!("чтение ввода остановилось"),
            Wake::Message(Some(msg)) => {
                if let Some(effect) = app.apply(msg) {
                    runner.dispatch(effect);
                }
                while let Ok(more) = messages.try_recv() {
                    if let Some(effect) = app.apply(more) {
                        runner.dispatch(effect);
                    }
                }
            }
            Wake::Message(None) => bail!("связь с демоном остановилась"),
            Wake::Tick => {}
            Wake::Quit => app.quit = true,
        }
    }
    if let Some(handle) = runner.speed.take() {
        handle.abort();
        let _ =
            tokio::time::timeout(Duration::from_secs(1), runner.client.speedtest_cancel()).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent};

    use super::*;

    fn mouse(kind: MouseEventKind) -> TermEvent {
        TermEvent::Mouse(MouseEvent {
            kind,
            column: 1,
            row: 1,
            modifiers: KeyModifiers::NONE,
        })
    }

    #[test]
    fn mouse_motion_is_filtered_before_a_redraw() {
        assert!(is_pointer_noise(&mouse(MouseEventKind::Moved)));
        assert!(is_pointer_noise(&mouse(MouseEventKind::Drag(
            MouseButton::Left
        ))));
        assert!(!is_pointer_noise(&mouse(MouseEventKind::ScrollDown)));
        assert!(!is_pointer_noise(&mouse(MouseEventKind::Down(
            MouseButton::Left
        ))));
        assert!(!is_pointer_noise(&TermEvent::Key(KeyEvent::new(
            KeyCode::Char('q'),
            KeyModifiers::NONE
        ))));
    }
}
