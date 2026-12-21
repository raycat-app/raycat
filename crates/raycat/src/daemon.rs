//! Демон: подписки → конфиг xray → процесс xray. Одна задача tokio разбирает
//! сигналы, результаты обновлений и завершение xray; сетевые запросы идут в
//! `spawn_blocking`.

mod control;
mod reload;

pub(crate) use self::reload::ConfigFile;
mod details;
mod measure;
mod report;

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::{Ipv4Addr, TcpListener};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use raycat_config::{Config, Mode, ProxyAuth, Subscription};
use raycat_netfilter::{NetfilterLock, Rules};
use raycat_proto::{
    Event, Mode as ApiMode, Status, Tunnel, UpdateResult, Updates, XrayState, XrayStatus,
};
use raycat_select::{PinTarget, Selector, SpeedSample};
use raycat_subscription::{Routing, Usage};
use raycat_xray::{Node, SpeedtestInbound};
use raycat_xray_api::XrayApi;
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::mpsc::{self, UnboundedSender};
use tokio::sync::oneshot;
use tokio::time::Instant;

use self::control::FIRST_SELECT_DELAY;
use crate::api::{self, Refusal, Shared};
use crate::gateway;
use crate::log::{self, Latch, error, info, warn};
use crate::paths;
use crate::plan;
use crate::schedule::{HEALTHY_UPTIME, RESTART_FIRST, next_restart_delay};
use crate::selection;
use crate::speedtest;
use crate::store::{Store, StoredPin};
use crate::tuning;
use crate::updater::{self, Outcome, Refresh, Source};
use crate::util::{config_urls, format_duration, local_zone, moment, now_unix, scrub};
use crate::xray::{Exit, Process};

const XRAY_CONFIG: &str = "xray.json";
/// Сколько при старте без кэша ждать первой попытки всех подписок.
const STARTUP_WAIT: Duration = Duration::from_secs(20);
/// Сколько раз подряд пробовать другой порт теста скорости, если xray не смог его занять.
const MAX_PORT_RETRIES: u32 = 3;
/// Изменения узлов в пределах этого срока дают один перезапуск xray.
const RESTART_DEBOUNCE: Duration = Duration::from_secs(3);
/// Сколько демон ждёт одну операцию с nftables/ip в blocking-задаче, прежде чем
/// вернуться к сигналам и API. Сами команды ограничены сильнее (10 с в `exec`).
const NETFILTER_TIMEOUT: Duration = Duration::from_secs(20);
/// Пока предыдущая проверка правил не закончилась, новую не запускаем; так guard не
/// плодит подпроцессы и не накладывает два `nft`/`ip` друг на друга.
const GUARD_RETRY: Duration = Duration::from_secs(5);

/// Результат обновления подписки: имя подписки, а не позиция. Подписки можно переставить,
/// пока обновление идёт, и тогда позиция уже не говорит, какой подписке он принадлежит.
type Finished = (String, Refresh);

/// Блокирует поток до сигнала остановки. `socket` — путь сокета API.
pub(crate) fn run(config: Config, file: ConfigFile, store: Store, socket: PathBuf) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("не удалось запустить рантайм tokio")?;
    let result = runtime.block_on(serve(config, file, store, socket));
    // Запрос к панели в spawn_blocking нельзя прервать: не ждём его дольше секунды.
    runtime.shutdown_timeout(Duration::from_secs(1));
    result
}

/// Состояние для `GET /v1/status` до первого обновления демоном.
fn initial_status(config: &Config) -> Status {
    let (mode, kill_switch) = match config.mode {
        Mode::Proxy { .. } => (ApiMode::Proxy, None),
        Mode::Gateway { kill_switch, .. } => (ApiMode::Gateway, Some(kill_switch)),
    };
    Status {
        version: crate::VERSION.to_owned(),
        mode,
        uptime_secs: 0,
        kill_switch,
        xray: XrayStatus {
            running: false,
            pid: None,
            restarts: 0,
            api_silent_secs: None,
            api_stuck: false,
        },
        tunnel: Tunnel::XrayDown,
        node: None,
        subscriptions: Vec::new(),
    }
}

async fn serve(config: Config, file: ConfigFile, store: Store, socket: PathBuf) -> Result<()> {
    // Сигналы ловятся до bind, установки правил и загрузки кэша: если остановка пришла
    // во время старта, ниже сработает тот же путь очистки, что и при штатном выходе.
    let mut terminate = signal(SignalKind::terminate()).context("не удалось поймать SIGTERM")?;
    let mut interrupt = signal(SignalKind::interrupt()).context("не удалось поймать SIGINT")?;
    let mut hangup = signal(SignalKind::hangup()).context("не удалось поймать SIGHUP")?;

    match (config.mode, &config.proxy_auth) {
        (Mode::Proxy { listen }, ProxyAuth::Off) if !listen.ip().is_loopback() => {
            warn!("прокси {listen} открыт без пароля (mode.auth = \"off\")");
        }
        (Mode::Proxy { .. }, _) => {}
        (Mode::Gateway { .. }, _) => gateway::preflight()?,
    }
    crate::xray::check_bin(&config.xray.path, paths::is_root())?;
    let machine_id = store.machine_id()?;
    let (shared, mut commands) = Shared::new(initial_status(&config));
    let api_socket = paths::xray_api_socket(&socket);
    let reserved = plan::reserved_ports(&config);
    let mut daemon = Daemon::new(
        config,
        file,
        store,
        &machine_id,
        api_socket,
        speedtest::new_inbound(free_port(&reserved)?)?,
        Arc::clone(&shared),
    )?;
    let listener = api::bind(&socket)?;
    let _socket_file = api::SocketFile::new(&socket)?;
    let server = tokio::spawn(api::serve(
        listener,
        api::router(Arc::clone(&shared)),
        paths::euid(),
    ));
    log::set_tap({
        let shared = Arc::clone(&shared);
        move |level, text| {
            shared.emit(Event::Warning {
                level: level.label().to_ascii_lowercase(),
                message: text.to_owned(),
            });
        }
    });
    if stop_requested(&mut terminate, &mut interrupt) {
        return stop_startup(server, &mut daemon).await;
    }
    // Правила ставятся до запуска xray, а при сбое подписки они остаются: это kill switch.
    let install = daemon.gateway.clone();
    if let Some(rules) = install
        && let Err(error) = daemon.install_gateway(&rules).await
    {
        shutdown(server, &mut daemon).await;
        return Err(error);
    }
    if stop_requested(&mut terminate, &mut interrupt) {
        return stop_startup(server, &mut daemon).await;
    }
    info!(
        "raycat {} запущен: {}, подписок: {}, состояние: {}, API: {}",
        crate::VERSION,
        plan::describe_mode(&daemon.config),
        daemon.subs.len(),
        daemon.store.root().display(),
        socket.display()
    );
    for warning in &daemon.config.warnings {
        warn!("{warning}");
    }
    let congestion = tuning::congestion(&daemon.config.xray.tcp_congestion);
    if let Some(line) = congestion.describe() {
        info!("{line}");
    }
    daemon.tcp_congestion = congestion.algorithm().map(str::to_owned);
    daemon.load_caches();
    if stop_requested(&mut terminate, &mut interrupt) {
        return stop_startup(server, &mut daemon).await;
    }

    let (tx, mut rx) = mpsc::unbounded_channel::<Finished>();
    loop {
        daemon.tick(&tx).await;
        let wake = daemon.next_wake();
        tokio::select! {
            _ = terminate.recv() => {
                info!("получен SIGTERM, останавливаюсь");
                break;
            }
            _ = interrupt.recv() => {
                info!("получен SIGINT, останавливаюсь");
                break;
            }
            _ = hangup.recv() => {
                info!("получен SIGHUP, обновляю подписки");
                daemon.refresh_all();
            }
            Some((name, refresh)) = rx.recv() => daemon.finished(&name, refresh),
            Some(command) = commands.recv() => daemon.command(command).await,
            exit = daemon.process.exited() => daemon.crashed(&exit),
            () = wait_until(wake) => {}
        }
    }
    shutdown(server, &mut daemon).await;
    Ok(())
}

/// Остановка пришла до выхода в основной цикл? После каждого шага старта проверяем
/// сигнал, чтобы не оставить правила и сокет без присмотра.
fn stop_requested(terminate: &mut Signal, interrupt: &mut Signal) -> bool {
    signal_pending(terminate) || signal_pending(interrupt)
}

/// Неблокирующая проверка: `poll_recv` без ожидания. Нулевой waker безопасен — в
/// основном цикле `recv` заново зарегистрирует настоящий.
fn signal_pending(signal: &mut Signal) -> bool {
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    matches!(signal.poll_recv(&mut context), std::task::Poll::Ready(_))
}

async fn stop_startup(
    server: tokio::task::JoinHandle<io::Result<()>>,
    daemon: &mut Daemon,
) -> Result<()> {
    info!("получен сигнал остановки во время запуска");
    shutdown(server, daemon).await;
    Ok(())
}

/// Общий путь остановки: штатный выход и отказ на старте снимают и правила, и сокет.
async fn shutdown(server: tokio::task::JoinHandle<io::Result<()>>, daemon: &mut Daemon) {
    server.abort();
    daemon.process.stop().await;
    // Не снимаем правила, пока предыдущая проверка guard или иначе истёкшая
    // операция ещё держит очередь netfilter.
    daemon.finish_guard().await;
    daemon.netfilter.wait_idle().await;
    let rules = daemon.gateway.clone();
    if let Some(rules) = rules
        && let Err(error) = daemon.remove_gateway(&rules).await
    {
        error!("{error:#}");
    }
}

/// Сериализует все операции с netfilter (`install`/`replace`/`remove`/`guard`/
/// `refresh_lan`): замок переносится в blocking-задачу и держится до её конца, даже
/// если вызывающий уже перестал ждать. Поэтому следующая операция не начнётся, пока
/// предыдущая tracking-задача жива.
#[derive(Clone)]
struct Netfilter {
    gate: Arc<tokio::sync::Mutex<()>>,
}

impl Netfilter {
    fn new() -> Self {
        Self {
            gate: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// Дедлайн для команд внутри задачи: чуть раньше общего, чтобы задача успела
    /// вернуть результат до внешнего таймаута.
    fn job_deadline(deadline: tokio::time::Instant) -> std::time::Instant {
        deadline
            .into_std()
            .checked_sub(NETFILTER_GRACE)
            .unwrap_or_else(std::time::Instant::now)
    }

    async fn run<T, F>(&self, what: &str, timeout: Duration, job: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(std::time::Instant) -> Result<T> + Send + 'static,
    {
        let deadline = tokio::time::Instant::now() + timeout;
        let Ok(permit) = tokio::time::timeout_at(deadline, self.gate.clone().lock_owned()).await
        else {
            bail!(
                "{what}: не дождалась предыдущей операции netfilter за {} с",
                timeout.as_secs()
            );
        };
        let job_deadline = Self::job_deadline(deadline);
        let mut handle = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            job(job_deadline)
        });
        match tokio::time::timeout_at(deadline, &mut handle).await {
            Ok(Ok(result)) => result,
            Ok(Err(error)) => Err(anyhow!("{what}: задача не выполнена: {error}")),
            Err(_) => Err(anyhow!("{what}: не уложилась в {} с", timeout.as_secs())),
        }
    }

    /// Ждёт, пока все предыдущие операции освободят очередь. Нужно на остановке:
    /// даже задача, чей срок ожидания истёк, должна завершиться до снятия правил,
    /// иначе shutdown завершился бы при живой tracking-задаче.
    async fn wait_idle(&self) {
        let _permit = self.gate.lock().await;
    }
}

const NETFILTER_GRACE: Duration = Duration::from_secs(1);

#[cfg(not(test))]
fn lock_netfilter() -> Result<NetfilterLock> {
    NetfilterLock::acquire().context("не удалось получить блокировку правил перехвата")
}

impl Daemon {
    async fn install_gateway(&mut self, rules: &Rules) -> Result<()> {
        #[cfg(test)]
        if self.gateway_test == GatewayTest::Stub {
            return Ok(());
        }
        let rules = rules.clone();
        self.netfilter
            .run(
                "установка правил перехвата",
                NETFILTER_TIMEOUT,
                move |deadline| gateway::install(&rules, deadline),
            )
            .await
    }

    async fn replace_gateway(&mut self, old: &Rules, new: &Rules) -> Result<()> {
        #[cfg(test)]
        if self.gateway_test == GatewayTest::Stub {
            return Ok(());
        }
        let (old, new) = (old.clone(), new.clone());
        self.netfilter
            .run(
                "замена правил перехвата",
                NETFILTER_TIMEOUT,
                move |deadline| gateway::replace(&old, &new, deadline),
            )
            .await
    }

    async fn remove_gateway(&mut self, rules: &Rules) -> Result<()> {
        #[cfg(test)]
        if self.gateway_test == GatewayTest::Stub {
            return Ok(());
        }
        let rules = rules.clone();
        self.netfilter
            .run(
                "снятие правил перехвата",
                NETFILTER_TIMEOUT,
                move |deadline| gateway::remove(&rules, deadline),
            )
            .await
    }
}

async fn wait_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending::<()>().await,
    }
}

/// Свободный порт на `127.0.0.1`: нужен только служебному входу теста скорости.
pub(crate) fn free_port(reserved: &[u16]) -> Result<u16> {
    for _ in 0..32 {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .context("не удалось занять свободный порт для теста скорости")?;
        let port = listener.local_addr()?.port();
        if !reserved.contains(&port) {
            return Ok(port);
        }
    }
    bail!("не удалось найти свободный порт для теста скорости")
}

struct Sub {
    source: Arc<Source>,
    /// Узлы последнего рабочего ответа (из кэша или свежие).
    nodes: Vec<Node>,
    due: Option<Instant>,
    in_flight: bool,
    /// Сбоев связи или панели подряд; ответы провайдера (заглушки, 4xx) счёт обнуляют.
    failures: u32,
    announce: Option<String>,
    /// Последняя проблема подписки: о ней пишется один раз, а не при каждой попытке.
    problem: Latch,
    /// Замечания к последнему рабочему ответу: в журнале только новые.
    warned: Vec<String>,
    /// Первая попытка получения (успешная или нет) уже закончилась.
    first_done: bool,
    /// Сведения провайдера для `GET /v1/status`.
    title: Option<String>,
    usage: Option<Usage>,
    /// Профиль маршрутизации из последнего рабочего ответа: из него собирается конфиг.
    routing: Option<Routing>,
    updated_at: Option<u64>,
    next_update: Option<u64>,
    last_error: Option<String>,
    /// Последний ответ провайдера — заглушка (срок вышел, подписка не найдена, лимит
    /// устройств): `Some(true)` — лимит устройств. Сбрасывается любым другим исходом.
    stub: Option<bool>,
    /// `profile-update-interval` последнего ответа: нужен при смене `update_interval`.
    provider_interval: Option<Duration>,
    /// Поколение расписания: растёт при смене `update_interval` через reload.
    interval_epoch: u64,
    /// Поколение, с которым был запущен текущий запрос обновления.
    refresh_epoch: u64,
}

/// Запрос `POST /v1/update`, ждущий результата обновления подписок.
struct PendingUpdate {
    /// Имена подписок, по которым ответ ещё не пришёл.
    waiting: Vec<String>,
    results: Vec<UpdateResult>,
    reply: oneshot::Sender<Result<Updates, Refusal>>,
}

type GuardResult = (Latch, Rules, Option<String>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Restart {
    Idle,
    Now,
    At(Instant),
}

/// Тестовый режим операций с правилами перехвата в `Daemon`.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GatewayTest {
    /// Обычный вызов `nft`/`ip`.
    System,
    /// Операции считаются успешными без вызова `nft`/`ip`.
    Stub,
}

struct Daemon {
    config: Config,
    /// Файл настроек: его перечитывают `POST /v1/reload` и `PATCH /v1/settings`.
    file: ConfigFile,
    /// Идентификатор устройства: нужен, чтобы пересоздать подписку при смене её масок.
    machine_id: String,
    store: Store,
    /// Путь Unix-сокета API xray: рядом с сокетом демона, наружу TCP не открывается.
    api_socket: PathBuf,
    /// Служебный вход xray для теста скорости: порт и учётные данные только в памяти.
    speedtest: SpeedtestInbound,
    /// Тест скорости идёт: закрепление узла меняется только им и не записывается на диск.
    speedtest_active: bool,
    /// Узел, выбранный до временного закрепления теста: вернётся после неудачного теста.
    speedtest_previous_selection: Option<String>,
    subs: Vec<Sub>,
    process: Process,
    /// Конфиг, который записан для xray, и число узлов в нём.
    applied: Option<Vec<u8>>,
    applied_nodes: usize,
    restart: Restart,
    backoff: Duration,
    /// Сколько раз подряд xray не смог занять порт speedtest и порт уже меняли.
    port_retries: u32,
    /// Старт без кэша: xray ждёт первой попытки всех подписок до этого срока.
    gather_until: Option<Instant>,
    /// Правила перехвата в режиме шлюза и время следующей проверки, что они на месте.
    gateway: Option<Rules>,
    /// Один хост — один владелец правил: блокировка живёт столько же, сколько демон.
    _netfilter_lock: Option<NetfilterLock>,
    /// Тест: замена правил перехвата отказывает с этим текстом, как если бы netfilter молчал.
    #[cfg(test)]
    rules_refusal: Option<&'static str>,
    /// Тест: операции netfilter считаются успешными без вызова `nft`/`ip`.
    #[cfg(test)]
    gateway_test: GatewayTest,
    next_guard: Instant,
    /// Когда в следующий раз пересчитать автоматическую локальную сеть.
    next_lan_check: Instant,
    /// Интервал пересчёта локальной сети; в тестах можно уменьшить.
    lan_refresh_interval: Duration,
    /// Очередь всех мутаций netfilter.
    netfilter: Netfilter,
    /// Tracking-задача проверки правил: результат забирается, даже если первый срок
    /// ожидания истёк; пока она жива, новую проверку и мутации не начинаем.
    guard_task: Option<tokio::task::JoinHandle<GuardResult>>,
    shared: Arc<Shared>,
    selector: Selector,
    /// Тег, закреплённый сейчас в балансировщике xray; `None` после его запуска.
    pinned_in_xray: Option<String>,
    xray_api: Option<XrayApi>,
    /// xray запущен с тем же конфигом, который собран сейчас: теги узлов совпадают.
    xray_current: bool,
    xray_started: Option<Instant>,
    /// Последний успешный ответ API xray на текущем процессе.
    last_api_ok: Option<Instant>,
    /// Неожиданные падения xray и перезапуски зависшего: счётчик «перезапускался» в шапке.
    /// Плановые перезапуски после смены настроек и узлов сюда не входят.
    xray_crashes: u32,
    /// Алгоритм TCP для соединений к узлам, выбранный при старте процесса.
    tcp_congestion: Option<String>,
    /// Предупреждение о буферах UDP уже проверено: оно один раз за запуск.
    udp_buffers_checked: bool,
    next_select: Instant,
    last_reason: Option<String>,
    pending_updates: Vec<PendingUpdate>,
    /// Отпечаток последнего применённого профиля провайдера: в журнал идёт только при изменении.
    provider_digest: Option<u64>,
    /// Повторяющиеся предупреждения: каждое пишется при появлении или смене текста.
    plan_problem: Latch,
    api_problem: Latch,
    pin_problem: Latch,
    selection_problem: Latch,
    guard_problem: Latch,
    /// История проверок узлов по имени: не больше восьми записей на узел.
    checks: details::Checks,
    /// Подробности узлов собранного конфига по тегу xray: тег уникален и не путает
    /// одноимённые узлы.
    node_details: HashMap<String, details::Details>,
}

/// Замеры из `speeds.json` в виде выборки для движка.
fn stored_speeds(store: &Store) -> Vec<SpeedSample> {
    store
        .load_speeds()
        .into_iter()
        .map(|(id, speed)| SpeedSample {
            id,
            bits_per_sec: speed.bits_per_sec,
            measured_at: Duration::from_secs(speed.measured_at),
        })
        .collect()
}

impl Daemon {
    fn new(
        config: Config,
        file: ConfigFile,
        store: Store,
        machine_id: &str,
        api_socket: PathBuf,
        speedtest: SpeedtestInbound,
        shared: Arc<Shared>,
    ) -> Result<Self> {
        let now = Instant::now();
        let gateway = plan::gateway_rules(&config)?;
        // В unit-тестах процесса без CAP_NET_BIND_SERVICE блокировку не занимаем:
        // реальный порт 1023 и отказ второго экземпляра проверяют e2e-тесты.
        #[cfg(not(test))]
        let netfilter_lock = gateway.as_ref().map(|_| lock_netfilter()).transpose()?;
        #[cfg(test)]
        let netfilter_lock: Option<NetfilterLock> = None;
        let pin = stored_pin(&store, &config);
        let mut selector = Selector::new(selection::settings(&config, pin), Vec::new());
        selector.set_speeds(stored_speeds(&store));
        let (resumed_at, urls) = (now_unix(), config_urls(&config));
        let subs = config
            .subscriptions
            .iter()
            .map(|subscription| -> Result<Sub> {
                let source = Arc::new(Source::new(&config, subscription, machine_id)?);
                // Кэш знает, когда подписку спрашивать в следующий раз и сколько сбоев
                // было до рестарта: не опрашиваем все панели сразу после каждого запуска.
                let resume = source.resume(&store, resumed_at);
                Ok(Sub {
                    source,
                    nodes: Vec::new(),
                    due: Some(resume.as_ref().map_or(now, |resume| now + resume.due_in)),
                    in_flight: false,
                    failures: resume.as_ref().map_or(0, |resume| resume.failures),
                    announce: None,
                    problem: Latch::default(),
                    warned: Vec::new(),
                    first_done: false,
                    title: None,
                    usage: None,
                    routing: None,
                    updated_at: None,
                    next_update: resume
                        .as_ref()
                        .map(|resume| resume.next_update)
                        .filter(|&at| at > 0),
                    last_error: resume
                        .and_then(|resume| resume.last_error)
                        .map(|text| scrub(&text, &urls)),
                    stub: None,
                    provider_interval: None,
                    interval_epoch: 0,
                    refresh_epoch: 0,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let process = Process::new(
            config.xray.path.clone(),
            store.path(XRAY_CONFIG),
            config.xray.memory_limit,
            api_socket.clone(),
        );
        Ok(Self {
            config,
            file,
            machine_id: machine_id.to_owned(),
            store,
            api_socket,
            speedtest,
            speedtest_active: false,
            speedtest_previous_selection: None,
            subs,
            process,
            applied: None,
            applied_nodes: 0,
            restart: Restart::Idle,
            backoff: RESTART_FIRST,
            port_retries: 0,
            gather_until: None,
            gateway,
            _netfilter_lock: netfilter_lock,
            #[cfg(test)]
            rules_refusal: None,
            #[cfg(test)]
            gateway_test: GatewayTest::System,
            next_guard: now + gateway::GUARD_INTERVAL,
            next_lan_check: now + gateway::LAN_REFRESH_INTERVAL,
            lan_refresh_interval: gateway::LAN_REFRESH_INTERVAL,
            netfilter: Netfilter::new(),
            guard_task: None,
            shared,
            selector,
            pinned_in_xray: None,
            xray_api: None,
            xray_current: false,
            xray_started: None,
            last_api_ok: None,
            xray_crashes: 0,
            tcp_congestion: None,
            udp_buffers_checked: false,
            next_select: now,
            last_reason: None,
            pending_updates: Vec::new(),
            provider_digest: None,
            plan_problem: Latch::default(),
            api_problem: Latch::default(),
            pin_problem: Latch::default(),
            selection_problem: Latch::default(),
            guard_problem: Latch::default(),
            checks: details::Checks::default(),
            node_details: HashMap::new(),
        })
    }

    /// Поднимает xray из кэша, не дожидаясь панелей. Без кэша ждёт первой попытки
    /// всех подписок, чтобы запустить xray один раз, а не по разу на каждую.
    fn load_caches(&mut self) {
        let store = self.store.clone();
        let urls = config_urls(&self.config);
        for sub in &mut self.subs {
            let name = sub.source.config().name.clone();
            if let Some(cached) = sub.source.cached(&store) {
                info!(
                    "подписка «{name}»: кэш от {}, узлов: {}",
                    moment(cached.fetched_at),
                    cached.nodes.len()
                );
                sub.nodes = cached.nodes;
                sub.title = cached
                    .info
                    .title
                    .as_deref()
                    .map(|title| scrub(title, &urls));
                sub.usage = cached.info.usage;
                sub.provider_interval = cached.info.update_interval;
                sub.routing = cached.info.routing;
                sub.updated_at = Some(cached.fetched_at);
            } else {
                info!("подписка «{name}»: кэша нет, получаю с сервера");
            }
        }
        if self.subs.iter().any(|sub| !sub.nodes.is_empty()) {
            let _ = self.reconcile();
        } else {
            self.gather_until = Some(Instant::now() + STARTUP_WAIT);
        }
    }

    fn finish_gathering(&mut self) {
        self.gather_until = None;
        let _ = self.reconcile();
    }

    /// Собирает конфиг из текущих узлов; если он изменился, записывает его и
    /// планирует перезапуск xray. Список кандидатов выбора обновляется и тогда,
    /// когда JSON конфига не изменился: от этого зависит ранг по `priority`.
    fn reconcile(&mut self) -> Result<bool, Refusal> {
        let inputs: Vec<(&Subscription, &[Node], Option<&Routing>)> = self
            .subs
            .iter()
            .map(|sub| {
                (
                    sub.source.config(),
                    sub.nodes.as_slice(),
                    sub.routing.as_ref(),
                )
            })
            .collect();
        let plan = match plan::compile_config(
            &self.config,
            &inputs,
            &self.api_socket,
            self.speedtest.clone(),
            self.tcp_congestion.as_deref(),
        ) {
            Ok(plan) => plan,
            Err(error) => {
                let urls = config_urls(&self.config);
                let text = format!(
                    "конфиг xray не собран: {}",
                    scrub(&format!("{error:#}"), &urls)
                );
                log::write(self.plan_problem.level(&text), format_args!("{text}"));
                // Пока рабочего конфига ещё не было, применять нечего: перечитывание
                // остальных ключей не должно падать из-за пустых подписок. Если же
                // старый xray работает, новый конфиг не собран — это ошибка, а не 200 OK.
                if self.applied.is_some() {
                    return Err(Refusal::Invalid(text));
                }
                return Ok(false);
            }
        };
        self.plan_problem.clear();
        if let Some(text) = provider_news(&mut self.provider_digest, plan.provider.as_ref()) {
            let urls = config_urls(&self.config);
            let text = scrub(&text, &urls);
            if plan
                .provider
                .as_ref()
                .is_some_and(|provider| provider.skipped.is_empty())
            {
                info!("{text}");
            } else {
                warn!("{text}");
            }
        }
        if plan.quic && !self.udp_buffers_checked {
            self.udp_buffers_checked = true;
            if let Some(message) = tuning::udp_buffers_warning() {
                warn!("{message}");
            }
        }
        let candidates = selection::candidates(&self.config, &plan.tags);
        let live: HashSet<String> = candidates
            .iter()
            .map(|candidate| candidate.id.clone())
            .collect();
        let node_details = details::from_config(&plan.json, &plan.tags);
        let changed = self.applied.as_deref() != Some(plan.json.as_slice());
        if changed {
            if let Err(error) = self.store.write_file(XRAY_CONFIG, &plan.json) {
                error!("{error:#}");
                return Err(Refusal::Unavailable(format!(
                    "не удалось записать конфиг xray: {error:#}"
                )));
            }
            if self.applied.is_none() {
                info!("конфиг xray собран, узлов: {}", plan.nodes);
            } else {
                info!(
                    "узлы изменились: было {}, стало {}",
                    self.applied_nodes, plan.nodes
                );
            }
            if plan.skipped > 0 {
                warn!(
                    "узлов, которые xray не поддерживает, пропущено: {}",
                    plan.skipped
                );
            }
            let first = self.applied.is_none();
            // Теги узлов в запущенном xray теперь не те: выбор ждёт его перезапуска.
            self.xray_current = false;
            // Старый тег в балансировщике относится к прежнему конфигу: тест скорости
            // не должен принять его за применение нового узла.
            self.pinned_in_xray = None;
            self.shared.set_xray_pin(None);
            self.applied = Some(plan.json);
            self.applied_nodes = plan.nodes;
            if first {
                self.restart = Restart::Now;
            } else if self.restart != Restart::Now {
                // Несколько изменений подряд сливаются в один перезапуск.
                self.restart = Restart::At(Instant::now() + RESTART_DEBOUNCE);
            }
        }
        self.checks.keep(&live);
        self.node_details = node_details;
        self.selector.set_candidates(candidates);
        Ok(changed)
    }

    /// Запускает то, что подошло по времени: перезапуск xray и обновления подписок.
    async fn tick(&mut self, tx: &UnboundedSender<Finished>) {
        let now = Instant::now();
        if self.gather_until.is_some_and(|deadline| deadline <= now) {
            self.finish_gathering();
        }
        self.drain_guard().await;
        if let Some((rules, refresh_lan)) = self.guard_due(now) {
            self.guard_gateway(rules, refresh_lan).await;
        }
        self.restart_process().await;
        if self.selecting() && self.next_select <= now {
            self.next_select = now + self.config.selection.check_interval;
            self.select_step().await;
        }
        self.check_api_hang();
        let due: Vec<String> = self
            .subs
            .iter()
            .filter(|sub| !sub.in_flight && sub.due.is_some_and(|at| at <= now))
            .map(|sub| sub.source.name().to_owned())
            .collect();
        for name in due {
            self.spawn_refresh(&name, tx);
        }
        self.publish();
    }

    /// Когда пора проверять правила и нужно ли заодно пересчитать локальную сеть.
    /// Вынесено из `tick`, чтобы проверять расписание и интервал без подпроцессов.
    fn guard_due(&mut self, now: Instant) -> Option<(Rules, bool)> {
        if self.gateway.is_none() || self.next_guard > now {
            return None;
        }
        if self.guard_task.is_some() {
            // Предыдущая проверка ещё не закончилась: подпроцессы не накладываем.
            self.next_guard = now + GUARD_RETRY;
            return None;
        }
        let rules = self.gateway.clone()?;
        self.next_guard = now + gateway::GUARD_INTERVAL;
        let refresh_lan = self.next_lan_check <= now;
        if refresh_lan {
            self.next_lan_check = now + self.lan_refresh_interval;
        }
        Some((rules, refresh_lan))
    }

    /// Проверяет правила в blocking-задаче. Latch возвращается из задачи, поэтому
    /// повторное предупреждение не появится из-за самого факта проверки; при таймауте
    /// задача остаётся на учёте и её результат будет применён при следующем tick,
    /// а `guard_busy` больше не может залипнуть. Раз в
    /// [`Self::lan_refresh_interval`] (по умолчанию [`gateway::LAN_REFRESH_INTERVAL`])
    /// пересчитывает автоопределённую локальную сеть: при смене подсети правила
    /// заменяются, а не только проверяются.
    async fn guard_gateway(&mut self, rules: Rules, refresh_lan: bool) {
        if self.guard_task.is_some() {
            return;
        }
        let latch = self.guard_problem.clone();
        let config = self.config.clone();
        self.guard_job(NETFILTER_TIMEOUT, move |permit, job_deadline| {
            let _permit = permit;
            let mut latch = latch;
            let mut rules = rules;
            let mut detection = None;
            if refresh_lan {
                match gateway::refresh_lan(&config, &rules, job_deadline) {
                    Ok(Some(next)) => rules = next,
                    Ok(None) => {}
                    Err(error) => detection = Some(format!("{error:#}")),
                }
            }
            gateway::guard(&rules, &mut latch, job_deadline);
            (latch, rules, detection)
        })
        .await;
    }

    /// Запускает проверку правил в blocking-задаче под очередью netfilter и
    /// удерживает её не дольше `timeout`. Задача вынесена параметром, чтобы тесты
    /// проверяли таймаут, занятую очередь и повторный запуск без `nft`/`ip`.
    async fn guard_job<F>(&mut self, timeout: Duration, job: F)
    where
        F: FnOnce(tokio::sync::OwnedMutexGuard<()>, std::time::Instant) -> GuardResult
            + Send
            + 'static,
    {
        if self.guard_task.is_some() {
            return;
        }
        let deadline = tokio::time::Instant::now() + timeout;
        let Ok(permit) =
            tokio::time::timeout_at(deadline, self.netfilter.gate.clone().lock_owned()).await
        else {
            error!(
                "проверка правил перехвата: не дождалась предыдущей операции netfilter за {} с",
                timeout.as_secs()
            );
            self.next_guard = tokio::time::Instant::now() + GUARD_RETRY;
            return;
        };
        let job_deadline = Netfilter::job_deadline(deadline);
        let mut handle = tokio::task::spawn_blocking(move || job(permit, job_deadline));
        match tokio::time::timeout_at(deadline, &mut handle).await {
            Ok(Ok(result)) => self.apply_guard_result(result),
            Ok(Err(error)) => {
                error!("проверка правил перехвата: задача не выполнена: {error}");
            }
            Err(_) => {
                error!(
                    "проверка правил перехвата не уложилась в {} с",
                    timeout.as_secs()
                );
                // Не теряем результат: задача держит permit очереди, а её итог
                // заберём в drain_guard/finish_guard, когда она завершится.
                self.guard_task = Some(handle);
                self.next_guard = tokio::time::Instant::now() + GUARD_RETRY;
            }
        }
    }

    fn apply_guard_result(&mut self, (latch, rules, detection): (Latch, Rules, Option<String>)) {
        self.guard_problem = latch;
        self.gateway = Some(rules);
        if let Some(error) = detection {
            error!("не удалось пересчитать локальную сеть: {error}");
        }
    }

    /// Забирает готовую tracking-задачу guard, не дожидаясь её, если она ещё идёт.
    async fn drain_guard(&mut self) {
        let Some(handle) = self.guard_task.as_ref() else {
            return;
        };
        if !handle.is_finished() {
            return;
        }
        let Some(handle) = self.guard_task.take() else {
            return;
        };
        match handle.await {
            Ok(result) => self.apply_guard_result(result),
            Err(error) => error!("проверка правил перехвата: задача не выполнена: {error}"),
        }
    }

    /// Дожидается tracking-задачи guard перед следующей мутацией netfilter
    /// (reload/shutdown), чтобы результат не потерялся и операции не пересеклись.
    async fn finish_guard(&mut self) {
        let Some(handle) = self.guard_task.take() else {
            return;
        };
        match handle.await {
            Ok(result) => self.apply_guard_result(result),
            Err(error) => error!("проверка правил перехвата: задача не выполнена: {error}"),
        }
    }

    /// Выбор узла идёт, пока работает xray, запущенный с текущим конфигом.
    fn selecting(&self) -> bool {
        self.xray_current && self.process.pid().is_some()
    }

    async fn restart_process(&mut self) {
        let due = match self.restart {
            Restart::Idle => false,
            Restart::Now => true,
            Restart::At(at) => at <= Instant::now(),
        };
        if !due {
            return;
        }
        self.restart = Restart::Idle;
        self.process.stop().await;
        self.drop_api();
        if let Err(error) = self.process.start().await {
            error!("{error:#}");
            self.schedule_restart();
            return;
        }
        // Проверки прошлого процесса к новому не относятся: выбранный узел снова «проверяется».
        self.selector.forget_health();
        self.xray_current = true;
        self.xray_started = Some(Instant::now());
        self.last_api_ok = None;
        self.next_select = Instant::now() + FIRST_SELECT_DELAY;
        self.shared.emit(Event::Xray {
            state: XrayState::Started,
            message: format!("pid {}", self.process.pid().unwrap_or_default()),
        });
    }

    fn schedule_restart(&mut self) {
        self.restart = Restart::At(Instant::now() + self.backoff);
        self.backoff = next_restart_delay(self.backoff);
    }

    fn crashed(&mut self, exit: &Exit) {
        if exit.uptime >= HEALTHY_UPTIME {
            self.backoff = RESTART_FIRST;
            self.port_retries = 0;
        }
        self.xray_crashes = self.xray_crashes.saturating_add(1);
        self.drop_api();
        self.shared.emit(Event::Xray {
            state: XrayState::Exited,
            message: exit.status.clone(),
        });
        error!(
            "xray завершился ({}) через {}, перезапуск через {}",
            exit.status,
            format_duration(exit.uptime),
            format_duration(self.backoff)
        );
        if exit.port_problem && self.retry_speedtest_port() {
            return;
        }
        if self.restart == Restart::Idle {
            self.schedule_restart();
        }
    }

    /// Порт теста скорости выбран один раз, а xray мог не успеть его занять: соседний
    /// процесс взял порт между проверкой и запуском. Пересобираем конфиг с новым портом.
    /// Число попыток ограничено: если порт занят кем-то постоянным, дальше обычный backoff.
    fn retry_speedtest_port(&mut self) -> bool {
        if self.port_retries >= MAX_PORT_RETRIES {
            warn!(
                "порт теста скорости занят, попытки кончились ({}); проверьте свободные порты",
                MAX_PORT_RETRIES
            );
            return false;
        }
        let reserved = plan::reserved_ports(&self.config);
        let port = match free_port(&reserved) {
            Ok(port) if port != self.speedtest.port => port,
            // Тот же порт не годится: xray только что не смог его занять.
            Ok(_) => match free_port(&reserved) {
                Ok(port) if port != self.speedtest.port => port,
                _ => {
                    warn!("не удалось выбрать другой порт теста скорости");
                    return false;
                }
            },
            Err(error) => {
                warn!("не удалось выбрать новый порт теста скорости: {error:#}");
                return false;
            }
        };
        self.port_retries = self.port_retries.saturating_add(1);
        let previous_port = self.speedtest.port;
        self.speedtest.port = port;
        let before = self.applied.clone();
        if self.reconcile().is_err() || self.applied == before {
            self.speedtest.port = previous_port;
            return false;
        }
        warn!(
            "xray не смог занять порт теста скорости: беру {port} (попытка {} из {MAX_PORT_RETRIES})",
            self.port_retries
        );
        self.restart = Restart::Now;
        true
    }

    fn next_wake(&self) -> Option<Instant> {
        let restart = match self.restart {
            Restart::Idle => None,
            Restart::Now => Some(Instant::now()),
            Restart::At(at) => Some(at),
        };
        let guard = self.gateway.as_ref().map(|_| self.next_guard);
        let select = self.selecting().then_some(self.next_select);
        self.subs
            .iter()
            .filter(|sub| !sub.in_flight)
            .filter_map(|sub| sub.due)
            .chain(restart)
            .chain(self.gather_until)
            .chain(guard)
            .chain(select)
            .min()
    }

    fn refresh_all(&mut self) {
        let now = Instant::now();
        for sub in self.subs.iter_mut().filter(|sub| !sub.in_flight) {
            sub.due = Some(now);
        }
    }

    fn spawn_refresh(&mut self, name: &str, tx: &UnboundedSender<Finished>) {
        let Some(sub) = self.subs.iter_mut().find(|sub| sub.source.name() == name) else {
            return;
        };
        sub.in_flight = true;
        sub.refresh_epoch = sub.interval_epoch;
        sub.due = None;
        let source = Arc::clone(&sub.source);
        let failures = sub.failures;
        let store = self.store.clone();
        let tx = tx.clone();
        let name = name.to_owned();
        drop(tokio::task::spawn_blocking(move || {
            let refresh = updater::refresh(&source, &store, failures, now_unix());
            let _ = tx.send((name, refresh));
        }));
    }

    /// Закрывает in-flight флаг и ставит следующий срок по текущему интервалу.
    /// Если `update_interval` сменился в полёте, старый `next_in` не используется.
    fn schedule_after_refresh(
        &mut self,
        index: usize,
        name: &str,
        refresh: &Refresh,
    ) -> Option<Duration> {
        let sub = self.subs.get_mut(index)?;
        sub.in_flight = false;
        sub.first_done = true;
        let interval_changed = sub.refresh_epoch != sub.interval_epoch;
        let next_in = if interval_changed {
            refresh.next_in_for(sub.source.config().update_interval)
        } else {
            refresh.next_in
        };
        sub.due = Some(Instant::now() + next_in);
        let next_update = now_unix().saturating_add(next_in.as_secs());
        sub.next_update = Some(next_update);
        if interval_changed && let Err(error) = self.store.update_next_update(name, next_update) {
            warn!("подписка «{name}»: не удалось сохранить новое расписание: {error:#}");
        }
        Some(next_in)
    }

    /// Результат обновления по имени подписки. Если такой подписки уже нет, результат
    /// отбрасывается: подписку удалили из настроек, пока она обновлялась.
    fn finished(&mut self, name: &str, refresh: Refresh) {
        let Some(index) = self.subs.iter().position(|sub| sub.source.name() == name) else {
            return;
        };
        let Some(sub) = self.subs.get(index) else {
            return;
        };
        let name = sub.source.config().name.clone();
        let Some(next_in) = self.schedule_after_refresh(index, &name, &refresh) else {
            return;
        };
        let urls = config_urls(&self.config);
        let result = update_result(&name, &refresh.outcome, &urls);
        self.shared.emit(if result.ok {
            Event::SubscriptionUpdated {
                subscription: name.clone(),
                nodes: result.nodes.unwrap_or_default(),
            }
        } else {
            Event::SubscriptionFailed {
                subscription: name.clone(),
                error: result.message.clone(),
            }
        });
        let Some(sub) = self.subs.get_mut(index) else {
            return;
        };
        let answer = refresh.stub;
        match refresh.outcome {
            Outcome::Applied(analysis) => {
                let analysis = *analysis;
                sub.failures = 0;
                sub.last_error = None;
                sub.stub = None;
                sub.updated_at = Some(now_unix());
                sub.title = analysis
                    .info
                    .title
                    .as_deref()
                    .map(|title| scrub(title, &urls));
                sub.usage.clone_from(&analysis.info.usage);
                sub.provider_interval = analysis.info.update_interval;
                sub.routing.clone_from(&analysis.info.routing);
                let summary = scrub(
                    &updater::summary(&analysis.info, analysis.nodes.len(), local_zone(), &urls),
                    &urls,
                );
                if sub.problem.clear() {
                    info!("{}", report::recovered(&name, &summary, next_in, &urls));
                } else {
                    info!("{}", report::updated(&name, &summary, next_in, &urls));
                }
                let warnings: Vec<String> = analysis
                    .warnings
                    .iter()
                    .map(|warning| scrub(warning, &urls))
                    .collect();
                for (level, text) in report::new_warnings(&name, &sub.warned, &warnings, &urls) {
                    log::write(level, format_args!("{text}"));
                }
                sub.warned = warnings;
                if let Some(announce) = analysis.info.announce.as_deref() {
                    let announce = scrub(announce, &urls);
                    if sub.announce.as_deref() != Some(announce.as_str()) {
                        info!("подписка «{name}»: объявление провайдера: {announce}");
                        sub.announce = Some(announce);
                    }
                }
                sub.nodes = analysis.nodes;
                if self.gather_until.is_none() {
                    let _ = self.reconcile();
                }
            }
            Outcome::Rejected(reason) => {
                sub.failures = 0;
                match answer {
                    Some(answer) => apply_stub(sub, &answer, &urls),
                    None => sub.stub = None,
                }
                let reason = scrub(&reason, &urls);
                let level = sub.problem.level(&reason);
                let line = report::rejected(&name, &reason, next_in, &urls);
                sub.last_error = Some(reason);
                log::write(level, format_args!("{line}"));
            }
            Outcome::Failed(message) => {
                sub.failures = sub.failures.saturating_add(1);
                sub.stub = None;
                let message = scrub(&message, &urls);
                let level = sub.problem.level(&message);
                let line = report::failed(&name, &message, next_in, &urls);
                sub.last_error = Some(message);
                log::write(level, format_args!("{line}"));
            }
        }
        self.complete_updates(&name, &result);
        if self.gather_until.is_some() && self.subs.iter().all(|sub| sub.first_done) {
            self.finish_gathering();
        }
    }
}

fn update_result(name: &str, outcome: &Outcome, urls: &[&str]) -> UpdateResult {
    match outcome {
        Outcome::Applied(analysis) => UpdateResult {
            subscription: name.to_owned(),
            ok: true,
            message: format!("узлов: {}", analysis.nodes.len()),
            nodes: Some(analysis.nodes.len()),
        },
        Outcome::Rejected(message) | Outcome::Failed(message) => UpdateResult {
            subscription: name.to_owned(),
            ok: false,
            message: scrub(message, urls),
            nodes: None,
        },
    }
}

/// Заглушка приносит сведения провайдера (срок, трафик, объявление), но не узлы:
/// узлы последнего рабочего ответа остаются.
fn apply_stub(sub: &mut Sub, answer: &updater::Stub, urls: &[&str]) {
    sub.title = answer.info.title.as_deref().map(|title| scrub(title, urls));
    sub.usage.clone_from(&answer.info.usage);
    if let Some(announce) = answer.info.announce.as_deref() {
        sub.announce = Some(scrub(announce, urls));
    }
    if answer.info.update_interval.is_some() {
        sub.provider_interval = answer.info.update_interval;
    }
    sub.stub = Some(answer.device_limit);
}

/// Закрепление из сохранённого файла; без него — из настроек.
fn stored_pin(store: &Store, config: &Config) -> Option<PinTarget> {
    match store.load_pin() {
        StoredPin::Node(id) => selection::parse_pin(&id),
        StoredPin::Off => None,
        StoredPin::Absent => selection::config_pin(config),
    }
}

/// Текст о профиле провайдера, если он появился или изменился с прошлого раза; иначе `None`.
fn provider_news(
    last: &mut Option<u64>,
    provider: Option<&plan::ProviderRouting>,
) -> Option<String> {
    let digest = provider.map(|provider| provider.digest);
    if digest == *last {
        return None;
    }
    *last = digest;
    provider.map(plan::provider_note)
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    use raycat_subscription::RoutingProfile;

    use raycat_config::Env;
    use raycat_proto::{SettingChange, SettingValue, SettingsPatch, XHTTP_PROVIDER};
    use raycat_select::Health;
    use raycat_subscription::analyze;

    use super::*;
    use crate::log::Level;
    use crate::testing::{FakePanel, TempDir, http_response};

    const ONE: &str = "ss://aes-128-gcm:secret@203.0.113.5:8388#One\n";
    const TWO: &str = "ss://aes-128-gcm:secret@203.0.113.6:8388#Two\n";
    const BOTH: &str = "ss://aes-128-gcm:secret@203.0.113.5:8388#One\nss://aes-128-gcm:secret@203.0.113.6:8388#Two\n";

    fn daemon(names: &[&str], temp: &TempDir) -> Daemon {
        daemon_with(names, "", temp)
    }

    /// Асинхронные `reload`/`patch`/`apply_config` в синхронных тестах.
    fn run<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    /// `extra` дописывается в конец настроек (например, раздел `[selection]`).
    fn daemon_with(names: &[&str], extra: &str, temp: &TempDir) -> Daemon {
        const API_SOCKET: &str = "/run/raycat/xray-api.sock";

        let mut text = String::new();
        for name in names {
            let _ = write!(
                text,
                "[[subscription]]\nname = \"{name}\"\nurl = \"https://{name}.example.com/sub/token1234\"\napp = \"happ\"\nplatform = \"windows\"\npriority = [\"Two\"]\n"
            );
        }
        text.push_str(extra);
        let config = Config::from_toml_str(&text, &Env::new()).unwrap();
        let store = Store::open(temp.path().to_path_buf()).unwrap();
        let (shared, _commands) = Shared::new(initial_status(&config));
        Daemon::new(
            config,
            ConfigFile::none(),
            store,
            "0d0af05ee8fd4dc29275718f2ce4dff1",
            PathBuf::from(API_SOCKET),
            speedtest::test_inbound(),
            shared,
        )
        .unwrap()
    }

    fn applied(links: &str) -> Refresh {
        applied_with_urls(links, &[])
    }

    fn applied_with_urls(links: &str, urls: &[&str]) -> Refresh {
        let mut analysis = analyze(200, &[], links.as_bytes());
        assert!(analysis.problem.is_none());
        for node in &mut analysis.nodes {
            node.name = crate::util::scrub(&node.name, urls);
        }
        Refresh {
            outcome: Outcome::Applied(Box::new(analysis)),
            next_in: Duration::from_secs(43_200),
            stub: None,
        }
    }

    fn failed() -> Refresh {
        Refresh {
            outcome: Outcome::Failed("нет связи".to_owned()),
            next_in: Duration::from_secs(30),
            stub: None,
        }
    }

    fn rejected(reason: &str) -> Refresh {
        Refresh {
            outcome: Outcome::Rejected(reason.to_owned()),
            next_in: Duration::from_secs(43_200),
            stub: None,
        }
    }

    /// Ответ провайдера-заглушки: отказ с настоящими сведениями, без узлов.
    fn stub(info: raycat_subscription::ProviderInfo, device_limit: bool) -> Refresh {
        Refresh {
            outcome: Outcome::Rejected("ответ провайдера не применён".to_owned()),
            next_in: Duration::from_secs(43_200),
            stub: Some(crate::updater::Stub { info, device_limit }),
        }
    }

    #[test]
    fn a_provider_answer_resets_the_failure_count_and_moves_the_next_attempt() {
        let temp = TempDir::new("rejected");
        let mut daemon = daemon(&["a"], &temp);
        daemon.load_caches();
        daemon.finished("a", applied(ONE));
        daemon.finished("a", failed());
        daemon.finished("a", failed());
        assert_eq!(daemon.subs[0].failures, 2);

        daemon.finished("a", rejected("все узлы — заглушки"));
        assert_eq!(daemon.subs[0].failures, 0);
        assert_eq!(daemon.subs[0].nodes.len(), 1);
        assert!(daemon.subs[0].due.unwrap() > Instant::now() + Duration::from_secs(43_000));
        let sub = &daemon.status().subscriptions[0];
        assert_eq!(sub.last_error.as_deref(), Some("все узлы — заглушки"));
        let wait = sub.next_update.unwrap().saturating_sub(now_unix());
        assert!((43_190..=43_200).contains(&wait), "{wait}");
    }

    #[test]
    fn a_repeated_problem_is_not_a_new_warning_until_the_subscription_recovers() {
        let temp = TempDir::new("latch");
        let mut daemon = daemon(&["a"], &temp);
        daemon.load_caches();
        daemon.finished("a", rejected("заглушка"));
        daemon.finished("a", rejected("заглушка"));
        assert_eq!(daemon.subs[0].problem.level("заглушка"), Level::Debug);
        assert_eq!(daemon.subs[0].problem.level("другая заглушка"), Level::Warn);

        daemon.finished("a", applied(ONE));
        assert!(!daemon.subs[0].problem.clear());
        assert_eq!(daemon.subs[0].problem.level("заглушка"), Level::Warn);
    }

    #[test]
    fn network_failures_and_provider_answers_share_one_problem_state() {
        let temp = TempDir::new("latch-failed");
        let mut daemon = daemon(&["a"], &temp);
        daemon.load_caches();
        daemon.finished("a", failed());
        daemon.finished("a", failed());
        assert_eq!(daemon.subs[0].problem.level("нет связи"), Level::Debug);
        daemon.finished("a", rejected("заглушка"));
        assert_eq!(daemon.subs[0].problem.level("заглушка"), Level::Debug);
        assert_eq!(daemon.subs[0].problem.level("нет связи"), Level::Warn);
    }

    #[test]
    fn skipped_stub_notes_are_remembered_between_updates() {
        let temp = TempDir::new("warned");
        let mut daemon = daemon(&["a"], &temp);
        daemon.load_caches();
        let with_stub = format!(
            "vless://00000000-0000-0000-0000-000000000000@0.0.0.0:1?security=none#Separator\n{ONE}"
        );
        daemon.finished("a", applied(&with_stub));
        assert_eq!(daemon.subs[0].warned.len(), 1);
        assert!(daemon.subs[0].warned[0].contains("Separator"));
        daemon.finished("a", applied(&with_stub));
        assert_eq!(daemon.subs[0].warned.len(), 1);
        daemon.finished("a", applied(ONE));
        assert_eq!(daemon.subs[0].warned, Vec::<String>::new());
    }

    #[test]
    fn without_a_cache_xray_starts_once_after_every_subscription_answered() {
        let temp = TempDir::new("gather");
        let mut daemon = daemon(&["a", "b"], &temp);
        daemon.load_caches();
        assert!(daemon.gather_until.is_some());

        daemon.finished("a", applied(ONE));
        assert!(daemon.gather_until.is_some());
        assert!(daemon.applied.is_none());
        assert_eq!(daemon.restart, Restart::Idle);

        daemon.finished("b", applied(TWO));
        assert!(daemon.gather_until.is_none());
        assert_eq!(daemon.applied_nodes, 2);
        assert_eq!(daemon.restart, Restart::Now);
    }

    #[test]
    fn a_failed_subscription_does_not_hold_xray_back() {
        let temp = TempDir::new("gather-failed");
        let mut daemon = daemon(&["a", "b"], &temp);
        daemon.load_caches();
        daemon.finished("b", failed());
        assert!(daemon.gather_until.is_some());
        daemon.finished("a", applied(ONE));
        assert!(daemon.gather_until.is_none());
        assert_eq!(daemon.applied_nodes, 1);
        assert_eq!(daemon.restart, Restart::Now);
    }

    #[test]
    fn when_every_subscription_failed_nothing_starts_yet() {
        let temp = TempDir::new("gather-none");
        let mut daemon = daemon(&["a"], &temp);
        daemon.load_caches();
        daemon.finished("a", failed());
        assert!(daemon.gather_until.is_none());
        assert!(daemon.applied.is_none());
        assert_eq!(daemon.restart, Restart::Idle);

        daemon.finished("a", applied(ONE));
        assert_eq!(daemon.restart, Restart::Now);
    }

    #[test]
    fn later_changes_are_merged_into_one_delayed_restart() {
        let temp = TempDir::new("debounce");
        let mut daemon = daemon(&["a", "b"], &temp);
        daemon.load_caches();
        daemon.finished("a", applied(ONE));
        daemon.finished("b", applied(TWO));
        daemon.restart = Restart::Idle;

        daemon.finished("a", applied(BOTH));
        let Restart::At(first) = daemon.restart else {
            panic!("ожидался отложенный перезапуск");
        };
        assert!(first > Instant::now());

        daemon.finished("b", applied(BOTH));
        assert!(matches!(daemon.restart, Restart::At(_)));
    }

    #[test]
    fn an_unchanged_answer_does_not_restart_xray() {
        let temp = TempDir::new("unchanged");
        let mut daemon = daemon(&["a"], &temp);
        daemon.load_caches();
        daemon.finished("a", applied(ONE));
        daemon.restart = Restart::Idle;
        daemon.finished("a", applied(ONE));
        assert_eq!(daemon.restart, Restart::Idle);
    }

    #[test]
    fn a_pending_immediate_restart_is_not_postponed() {
        let temp = TempDir::new("pending-now");
        let mut daemon = daemon(&["a"], &temp);
        daemon.load_caches();
        daemon.finished("a", applied(ONE));
        assert_eq!(daemon.restart, Restart::Now);
        daemon.finished("a", applied(BOTH));
        assert_eq!(daemon.restart, Restart::Now);
    }

    fn choice(daemon: &mut Daemon) -> Option<String> {
        daemon.selector.step(selection::now(), &[]).selected_id
    }

    #[test]
    fn a_pin_is_validated_saved_and_applied() {
        let temp = TempDir::new("pin-set");
        let mut daemon = daemon(&["a"], &temp);
        daemon.load_caches();
        daemon.finished("a", applied(BOTH));
        // Без данных о здоровье движок берёт лучший по рангу узел: маска `Two` стоит первой.
        assert_eq!(choice(&mut daemon).as_deref(), Some("a/Two"));

        assert!(matches!(
            daemon.set_pin(Some("a/Nope")),
            Err(Refusal::NotFound(_))
        ));
        assert!(matches!(
            daemon.set_pin(Some("плохо")),
            Err(Refusal::Invalid(_))
        ));
        assert_eq!(daemon.store.load_pin(), StoredPin::Absent);

        let pinned = daemon.set_pin(Some("a/One")).unwrap();
        assert_eq!(pinned.node.as_deref(), Some("a/One"));
        assert_eq!(daemon.store.load_pin(), StoredPin::Node("a/One".to_owned()));
        assert_eq!(choice(&mut daemon).as_deref(), Some("a/One"));
        let node = daemon.status().node.unwrap();
        assert_eq!((node.id.as_str(), node.pinned), ("a/One", true));
    }

    #[test]
    fn ranks_from_priority_masks_decide_among_live_nodes() {
        let temp = TempDir::new("ranks");
        let mut daemon = daemon(&["a"], &temp);
        daemon.load_caches();
        daemon.finished("a", applied(BOTH));
        let alive = |tag: &str| Health {
            tag: tag.to_owned(),
            alive: true,
            latency_ms: 50,
            checked_at: Duration::from_secs(1_000),
            error: None,
        };
        let health = [alive("node-001-main"), alive("node-002-main")];
        let decision = daemon.selector.step(Duration::from_secs(1_001), &health);
        assert_eq!(decision.selected_id.as_deref(), Some("a/Two"));
    }

    #[test]
    fn a_saved_pin_survives_a_restart_and_beats_the_config() {
        let temp = TempDir::new("pin-saved");
        {
            let mut first = daemon(&["a"], &temp);
            first.load_caches();
            first.finished("a", applied(BOTH));
            first.set_pin(Some("a/One")).unwrap();
        }
        let mut second = daemon_with(&["a"], "[selection]\npin = \"a/Two\"\n", &temp);
        second.load_caches();
        second.finished("a", applied(BOTH));
        assert_eq!(choice(&mut second).as_deref(), Some("a/One"));
    }

    #[test]
    fn unpinning_overrides_the_pin_from_the_config() {
        let temp = TempDir::new("pin-config");
        let config = "[selection]\npin = \"a/One\"\n";
        let mut first = daemon_with(&["a"], config, &temp);
        first.load_caches();
        first.finished("a", applied(BOTH));
        assert_eq!(choice(&mut first).as_deref(), Some("a/One"));

        assert_eq!(first.set_pin(None).unwrap().node, None);
        assert_eq!(first.store.load_pin(), StoredPin::Off);
        // Движок не прыгает без данных о здоровье: узел меняется, когда проверки покажут выигрыш.
        assert_eq!(choice(&mut first).as_deref(), Some("a/One"));

        let mut second = daemon_with(&["a"], config, &temp);
        second.load_caches();
        second.finished("a", applied(BOTH));
        assert_eq!(choice(&mut second).as_deref(), Some("a/Two"));
    }

    #[test]
    fn the_config_pin_applies_without_a_saved_one() {
        let temp = TempDir::new("pin-from-config");
        let mut daemon = daemon_with(&["a"], "[selection]\npin = \"a/One\"\n", &temp);
        daemon.load_caches();
        daemon.finished("a", applied(BOTH));
        assert_eq!(choice(&mut daemon).as_deref(), Some("a/One"));
    }

    #[test]
    fn an_update_request_waits_for_every_subscription() {
        let temp = TempDir::new("update-all");
        let mut daemon = daemon(&["a", "b"], &temp);
        daemon.load_caches();
        let (reply, mut answer) = oneshot::channel();
        daemon.start_update(None, reply);
        assert!(answer.try_recv().is_err());

        daemon.finished("a", applied(ONE));
        assert!(answer.try_recv().is_err());
        daemon.finished("b", failed());
        let updates = answer.try_recv().unwrap().unwrap();
        assert_eq!(updates.results.len(), 2);
        assert!(updates.results[0].ok && updates.results[0].nodes == Some(1));
        assert_eq!(updates.results[0].subscription, "a");
        assert!(!updates.results[1].ok);
        assert_eq!(updates.results[1].message, "нет связи");
        assert!(daemon.pending_updates.is_empty());
    }

    #[test]
    fn an_update_request_can_name_one_subscription() {
        let temp = TempDir::new("update-one");
        let mut daemon = daemon(&["a", "b"], &temp);
        daemon.load_caches();
        let (reply, mut answer) = oneshot::channel();
        daemon.start_update(Some("b"), reply);
        daemon.finished("b", applied(TWO));
        let updates = answer.try_recv().unwrap().unwrap();
        assert_eq!(updates.results.len(), 1);
        assert_eq!(updates.results[0].subscription, "b");
    }

    #[test]
    fn updating_an_unknown_subscription_is_refused() {
        let temp = TempDir::new("update-unknown");
        let mut daemon = daemon(&["a"], &temp);
        let (reply, mut answer) = oneshot::channel();
        daemon.start_update(Some("x"), reply);
        let refusal = answer.try_recv().unwrap().unwrap_err();
        assert!(matches!(refusal, Refusal::NotFound(ref text) if text.contains("«x»")));
        assert!(daemon.pending_updates.is_empty());
    }

    #[test]
    fn status_shows_masked_links_errors_and_the_current_node() {
        let temp = TempDir::new("status");
        let mut daemon = daemon(&["a"], &temp);
        daemon.load_caches();
        daemon.finished("a", applied(ONE));
        assert!(daemon.status().node.is_none());
        choice(&mut daemon);

        let status = daemon.status();
        assert_eq!(status.mode, ApiMode::Proxy);
        assert_eq!(status.kill_switch, None);
        assert!(!status.xray.running);
        let node = status.node.unwrap();
        assert_eq!((node.id.as_str(), node.pinned), ("a/One", false));
        assert!(node.reason.is_none());
        let sub = &status.subscriptions[0];
        assert_eq!(sub.url, "https://a.example.com/…1234");
        assert_eq!(sub.nodes, 1);
        assert!(sub.last_error.is_none() && sub.updated_at.is_some() && !sub.updating);
        assert!(sub.next_update.is_some());

        daemon.finished("a", failed());
        let sub = &daemon.status().subscriptions[0];
        assert_eq!(sub.last_error.as_deref(), Some("нет связи"));
        assert_eq!(sub.nodes, 1);
    }

    #[test]
    fn provider_text_is_scrubbed_when_stored_and_returned() {
        let temp = TempDir::new("provider-scrub");
        let mut daemon = daemon(&["a"], &temp);
        daemon.load_caches();
        let url = "https://a.example.com/sub/token1234";
        let mut analysis = analyze(200, &[], ONE.as_bytes());
        analysis.info.title = Some(format!("VPN {url} token1234\u{1b}[31m"));
        analysis.info.announce = Some(format!("акция token1234 {url}\u{7}"));
        analysis.warnings = vec![format!("узел «token1234»: {url}")];
        let refresh = Refresh {
            outcome: Outcome::Applied(Box::new(analysis)),
            next_in: Duration::from_secs(60),
            stub: None,
        };
        daemon.finished("a", refresh);

        let sub = &daemon.subs[0];
        let title = sub.title.as_deref().unwrap_or_default();
        let announce = sub.announce.as_deref().unwrap_or_default();
        assert!(
            !title.contains("token1234") && !title.contains(url),
            "{title}"
        );
        assert!(
            title.contains("<ссылка скрыта>") && title.contains("…1234"),
            "{title}"
        );
        assert!(!title.chars().any(char::is_control), "{title:?}");
        assert!(
            !announce.contains("token1234") && !announce.contains(url),
            "{announce}"
        );
        assert!(!announce.chars().any(char::is_control), "{announce:?}");
        assert_eq!(sub.warned.len(), 1);
        assert!(
            !sub.warned[0].contains("token1234") && !sub.warned[0].contains(url),
            "{}",
            sub.warned[0]
        );

        let status = daemon.status();
        let json = serde_json::to_string(&status).unwrap();
        assert!(!json.contains("token1234"), "{json}");
        assert!(!json.contains("https://a.example.com/sub/"), "{json}");
        let shown = &status.subscriptions[0];
        assert!(
            !shown
                .title
                .as_deref()
                .unwrap_or_default()
                .contains("token1234"),
            "{shown:?}"
        );
        assert!(
            !shown
                .announce
                .as_deref()
                .unwrap_or_default()
                .contains("token1234"),
            "{shown:?}"
        );

        let failed = Refresh {
            outcome: Outcome::Failed(format!("сбой {url} token1234\n\u{1b}[31m")),
            next_in: Duration::from_secs(30),
            stub: None,
        };
        daemon.finished("a", failed);
        let sub = &daemon.subs[0];
        let error = sub.last_error.as_deref().unwrap_or_default();
        assert!(
            !error.contains("token1234") && !error.contains(url),
            "{error}"
        );
        assert!(!error.chars().any(char::is_control), "{error:?}");
        let status = daemon.status();
        let status_error = status.subscriptions[0]
            .last_error
            .as_deref()
            .unwrap_or_default();
        assert!(
            !status_error.contains("token1234") && !status_error.contains(url),
            "{status_error}"
        );
    }

    #[test]
    fn a_provider_stub_scrubs_title_and_announce() {
        let temp = TempDir::new("stub-scrub");
        let mut daemon = daemon(&["a"], &temp);
        let url = "https://a.example.com/sub/token1234";
        let info = raycat_subscription::ProviderInfo {
            title: Some(format!("VPN {url} token1234")),
            announce: Some(format!("акция token1234 {url}\u{1b}[31m")),
            ..Default::default()
        };
        daemon.finished("a", stub(info, false));
        let sub = &daemon.subs[0];
        let title = sub.title.as_deref().unwrap_or_default();
        let announce = sub.announce.as_deref().unwrap_or_default();
        assert!(
            !title.contains("token1234") && !title.contains(url),
            "{title}"
        );
        assert!(
            !announce.contains("token1234") && !announce.contains(url),
            "{announce}"
        );
        assert!(!announce.chars().any(char::is_control), "{announce:?}");
    }

    #[test]
    fn provider_node_names_are_scrubbed_in_status_and_nodes() {
        let temp = TempDir::new("node-name-scrub");
        let mut daemon = daemon(&["a"], &temp);
        daemon.load_caches();
        let links =
            "ss://aes-128-gcm:secret@203.0.113.5:8388#https://panel.example.com/SECRET1234\n";
        daemon.finished("a", applied(links));
        let stored = &daemon.subs[0].nodes[0].name;
        assert!(!stored.contains("SECRET1234"), "{stored}");
        assert!(stored.contains("<ссылка скрыта>"), "{stored}");
        choice(&mut daemon);
        let status = daemon.status();
        let node = status.node.unwrap();
        assert!(!node.name.contains("SECRET1234"), "{}", node.name);
        assert!(!node.id.contains("SECRET1234"), "{}", node.id);
        assert!(node.name.contains("<ссылка скрыта>"), "{}", node.name);
        let view = daemon.nodes_view();
        let shown = view.nodes.iter().find(|node| !node.excluded).unwrap();
        assert!(!shown.name.contains("SECRET1234"), "{}", shown.name);
        assert!(!shown.id.contains("SECRET1234"), "{}", shown.id);
    }

    #[test]
    fn scrubbed_node_names_round_trip_through_pin_speedtest_and_deny() {
        let temp = TempDir::new("node-name-roundtrip");
        let url = "https://a.example.com/sub/token1234";
        let links = "ss://aes-128-gcm:secret@203.0.113.5:8388#Node-token1234\n";
        let mut daemon = daemon(&["a"], &temp);
        daemon.load_caches();
        daemon.finished("a", applied_with_urls(links, &[url]));
        assert_eq!(daemon.subs[0].nodes[0].name, "Node-…1234");
        choice(&mut daemon);

        let view = daemon.nodes_view();
        let shown = view.nodes.iter().find(|node| !node.excluded).unwrap();
        assert_eq!(
            (shown.id.as_str(), shown.name.as_str()),
            ("a/Node-…1234", "Node-…1234")
        );
        let status = daemon.status();
        let current = status.node.unwrap();
        assert_eq!(
            (current.id.as_str(), current.name.as_str()),
            ("a/Node-…1234", "Node-…1234")
        );

        let pinned = daemon.set_pin(Some(&shown.id)).unwrap();
        assert_eq!(pinned.node.as_deref(), Some("a/Node-…1234"));
        assert_eq!(
            daemon.store.load_pin(),
            StoredPin::Node("a/Node-…1234".to_owned())
        );
        let selected = daemon.speedtest_node(Some(&shown.id)).unwrap();
        assert_eq!(
            (selected.id.as_str(), selected.name.as_str()),
            ("a/Node-…1234", "Node-…1234")
        );
        let unknown = daemon.speedtest_node(Some("a/token1234")).unwrap_err();
        let Refusal::NotFound(text) = unknown else {
            panic!("ожидался отказ NotFound");
        };
        assert!(!text.contains("token1234"), "{text}");
        assert!(text.contains("a/…1234"), "{text}");

        let denied_temp = TempDir::new("node-name-deny");
        let mut denied = daemon_with(&["a"], "deny = [\"Node-…1234\"]\n", &denied_temp);
        denied.load_caches();
        denied.finished("a", applied_with_urls(links, &[url]));
        let view = denied.nodes_view();
        assert!(view.selected.is_none());
        let excluded: Vec<(&str, &str)> = view
            .nodes
            .iter()
            .filter(|node| node.excluded)
            .map(|node| (node.id.as_str(), node.name.as_str()))
            .collect();
        assert_eq!(excluded, [("a/Node-…1234", "Node-…1234")]);
    }

    #[test]
    fn a_provider_stub_gives_the_reason_and_keeps_the_nodes() {
        let temp = TempDir::new("stub-note");
        let mut daemon = daemon(&["a"], &temp);
        daemon.load_caches();
        daemon.finished("a", applied(ONE));
        assert!(daemon.status().subscriptions[0].note.is_none());
        let info = raycat_subscription::ProviderInfo {
            announce: Some("Продлите подписку".to_owned()),
            ..Default::default()
        };
        daemon.finished("a", stub(info, true));
        let sub = &daemon.status().subscriptions[0];
        assert_eq!(sub.note.as_deref(), Some("лимит устройств"));
        assert_eq!(sub.announce.as_deref(), Some("Продлите подписку"));
        assert_eq!(sub.nodes, 1);
        daemon.finished("a", failed());
        assert!(daemon.status().subscriptions[0].note.is_none());
    }

    #[test]
    fn an_expired_stub_says_when_the_subscription_expired() {
        let temp = TempDir::new("stub-expired");
        let mut daemon = daemon(&["a"], &temp);
        let expire = 1_000;
        let info = raycat_subscription::ProviderInfo {
            usage: Some(raycat_subscription::Usage {
                expire,
                ..Default::default()
            }),
            ..Default::default()
        };
        daemon.finished("a", stub(info, false));
        assert_eq!(
            daemon.status().subscriptions[0].note,
            Some(format!(
                "истекла {}",
                crate::util::format_date(expire, crate::util::local_zone())
            ))
        );
    }

    #[test]
    fn a_denied_node_is_listed_as_excluded_and_never_selected() {
        let temp = TempDir::new("excluded-view");
        let mut daemon = daemon_with(&["a"], "deny = [\"Two\"]\n", &temp);
        daemon.load_caches();
        daemon.finished("a", applied(BOTH));
        choice(&mut daemon);
        let view = daemon.nodes_view();
        assert_eq!(view.selected.as_deref(), Some("a/One"));
        let excluded: Vec<&str> = view
            .nodes
            .iter()
            .filter(|node| node.excluded)
            .map(|node| node.id.as_str())
            .collect();
        assert_eq!(excluded, ["a/Two"]);
    }

    #[test]
    fn a_crash_counts_as_an_xray_restart() {
        let temp = TempDir::new("crash-count");
        let mut daemon = daemon(&["a"], &temp);
        assert_eq!(daemon.status().xray.restarts, 0);
        daemon.crashed(&Exit {
            status: "exit status: 1".to_owned(),
            uptime: Duration::from_secs(1),
            port_problem: false,
        });
        assert_eq!(daemon.status().xray.restarts, 1);
    }

    fn crashed_with_busy_port(daemon: &mut Daemon) {
        daemon.crashed(&Exit {
            status: "exit status: 1".to_owned(),
            uptime: Duration::from_secs(1),
            port_problem: true,
        });
    }

    #[test]
    fn a_busy_speedtest_port_is_replaced_and_the_config_rebuilt() {
        let temp = TempDir::new("port-retry");
        let mut daemon = daemon(&["a"], &temp);
        daemon.load_caches();
        daemon.finished("a", applied(ONE));
        let before_port = daemon.speedtest.port;
        let before_config = daemon.applied.clone();

        crashed_with_busy_port(&mut daemon);
        assert_ne!(daemon.speedtest.port, before_port);
        assert_ne!(daemon.applied, before_config);
        assert_eq!(daemon.restart, Restart::Now);
        assert_eq!(daemon.port_retries, 1);
    }

    #[test]
    fn speedtest_port_retries_are_bounded() {
        let temp = TempDir::new("port-retry-limit");
        let mut daemon = daemon(&["a"], &temp);
        daemon.load_caches();
        daemon.finished("a", applied(ONE));
        for _ in 0..MAX_PORT_RETRIES {
            daemon.restart = Restart::Idle;
            crashed_with_busy_port(&mut daemon);
        }
        assert_eq!(daemon.port_retries, MAX_PORT_RETRIES);
        let settled = daemon.speedtest.port;
        let settled_config = daemon.applied.clone();

        daemon.restart = Restart::Idle;
        crashed_with_busy_port(&mut daemon);
        assert_eq!(daemon.speedtest.port, settled);
        assert_eq!(daemon.applied, settled_config);
        assert_ne!(daemon.restart, Restart::Now);
    }

    #[test]
    fn nodes_view_lists_the_candidates() {
        let temp = TempDir::new("nodes-view");
        let mut daemon = daemon(&["a"], &temp);
        daemon.load_caches();
        daemon.finished("a", applied(BOTH));
        choice(&mut daemon);
        let view = daemon.nodes_view();
        assert_eq!(view.selected.as_deref(), Some("a/Two"));
        let names: Vec<&str> = view.nodes.iter().map(|node| node.name.as_str()).collect();
        assert_eq!(names, ["One", "Two"]);
        assert!(!view.nodes[0].selected && view.nodes[1].selected);
        assert!(view.nodes.iter().all(|node| node.uplink_bytes.is_none()));
    }

    #[test]
    fn duplicate_node_names_keep_the_details_of_the_compiled_node() {
        let temp = TempDir::new("duplicate-details");
        let mut daemon = daemon(&["a"], &temp);
        daemon.load_caches();
        let skipped = Node {
            name: "Same".to_owned(),
            outbounds: vec![serde_json::json!({
                "tag": "proxy",
                "protocol": "freedom",
                "settings": {}
            })],
        };
        let kept = Node {
            name: "Same".to_owned(),
            outbounds: vec![serde_json::json!({
                "tag": "proxy",
                "protocol": "shadowsocks",
                "settings": {"servers": [{
                    "address": "203.0.113.5",
                    "port": 8388,
                    "password": "node-secret",
                    "method": "aes-128-gcm"
                }]}
            })],
        };
        daemon.subs[0].nodes = vec![skipped, kept];
        let _ = daemon.reconcile();
        assert_eq!(daemon.applied_nodes, 1);

        let tag = tag_of(&daemon, "a/Same");
        let failed = Health {
            error: Some("dial tcp 203.0.113.5:8388: node-secret".to_owned()),
            ..check_at(&tag, 10, false)
        };
        daemon.record_checks(std::slice::from_ref(&failed));
        let _ = daemon
            .selector
            .step(selection::now(), std::slice::from_ref(&failed));

        let view = daemon.nodes_view();
        let live: Vec<&raycat_proto::Node> = view
            .nodes
            .iter()
            .filter(|node| node.id == "a/Same" && !node.excluded)
            .collect();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].tag, tag);
        assert_eq!(live[0].protocol.as_deref(), Some("shadowsocks"));
        let error = live[0].last_error.clone().unwrap();
        assert!(!error.contains("203.0.113.5"), "{error}");
        assert!(!error.contains("node-secret"), "{error}");
    }

    #[test]
    fn a_restart_keeps_the_cached_schedule_and_failures() {
        let temp = TempDir::new("resume-daemon");
        let panel = FakePanel::start(|_| http_response("200 OK", &[], BOTH));
        let text = format!(
            "[[subscription]]\nname = \"a\"\nurl = \"{}\"\nallow_http = true\napp = \"happ\"\nplatform = \"windows\"\npriority = [\"Two\"]\n",
            panel.url("/sub/token1234")
        );
        let config = Config::from_toml_str(&text, &Env::new()).unwrap();
        let machine_id = "0d0af05ee8fd4dc29275718f2ce4dff1";
        let store = Store::open(temp.path().to_path_buf()).unwrap();
        let (shared, _commands) = Shared::new(initial_status(&config));
        let daemon = Daemon::new(
            config.clone(),
            ConfigFile::none(),
            store.clone(),
            machine_id,
            PathBuf::from("/run/raycat/xray-api.sock"),
            speedtest::test_inbound(),
            shared,
        )
        .unwrap();
        // Первый запуск без кэша: подписку спрашиваем сразу.
        assert!(daemon.subs[0].due.unwrap() <= Instant::now());

        let source = Source::new(&config, &config.subscriptions[0], machine_id).unwrap();
        let refreshed = updater::refresh(&source, &store, 0, now_unix());
        assert!(matches!(refreshed.outcome, Outcome::Applied(_)));
        let (mut state, _) = store.load("a");
        state.failures = 2;
        state.last_error = Some("нет связи".to_owned());
        store.save_state("a", &state).unwrap();

        let (shared, _commands) = Shared::new(initial_status(&config));
        let restarted = Daemon::new(
            config,
            ConfigFile::none(),
            store,
            machine_id,
            PathBuf::from("/run/raycat/xray-api.sock"),
            speedtest::test_inbound(),
            shared,
        )
        .unwrap();
        let sub = &restarted.subs[0];
        assert_eq!(sub.failures, 2);
        assert_eq!(sub.last_error.as_deref(), Some("нет связи"));
        assert_eq!(sub.next_update, Some(state.next_update));
        let wait = sub.due.unwrap().saturating_duration_since(Instant::now());
        assert!(wait > Duration::from_secs(10 * 3_600), "{wait:?}");
    }

    #[test]
    fn subscription_events_reach_the_stream() {
        let temp = TempDir::new("events");
        let mut daemon = daemon(&["a"], &temp);
        let mut events = daemon.shared.subscribe();
        daemon.load_caches();
        daemon.finished("a", applied(ONE));
        daemon.finished("a", failed());
        assert_eq!(
            events.try_recv().unwrap(),
            Event::SubscriptionUpdated {
                subscription: "a".to_owned(),
                nodes: 1
            }
        );
        assert_eq!(
            events.try_recv().unwrap(),
            Event::SubscriptionFailed {
                subscription: "a".to_owned(),
                error: "нет связи".to_owned()
            }
        );
    }

    fn provider(site: &str) -> plan::ProviderRouting {
        let profile = RoutingProfile {
            name: "Тест".to_owned(),
            direct_sites: vec![site.to_owned()],
            ..RoutingProfile::default()
        };
        plan::translate(&profile).0
    }

    #[test]
    fn a_provider_profile_is_announced_when_it_appears_or_changes() {
        let mut last = None;
        let first = provider("example.ru");
        assert!(provider_news(&mut last, Some(&first)).is_some());
        assert_eq!(provider_news(&mut last, Some(&first)), None);

        let same_counts = provider("example.org");
        assert!(provider_news(&mut last, Some(&same_counts)).is_some());
        assert_eq!(provider_news(&mut last, Some(&same_counts)), None);

        assert_eq!(provider_news(&mut last, None), None);
        assert!(provider_news(&mut last, Some(&first)).is_some());
    }

    /// Текст настроек с одной подпиской «a»; `extra_sub` — строки внутри её блока.
    fn config_text(extra_sub: &str, extra: &str) -> String {
        format!(
            "[[subscription]]\nname = \"a\"\nurl = \"https://a.example.com/sub/token1234\"\napp = \"happ\"\nplatform = \"windows\"\npriority = [\"Two\"]\n{extra_sub}{extra}"
        )
    }

    fn parsed(text: &str) -> Config {
        Config::from_toml_str(text, &Env::new()).unwrap()
    }

    #[test]
    fn a_selection_change_applies_without_restarting_xray() {
        let temp = TempDir::new("reload-selection");
        let mut daemon = daemon(&["a"], &temp);
        daemon.load_caches();
        daemon.finished("a", applied(BOTH));
        daemon.restart = Restart::Idle;
        let before = daemon.applied.clone();
        let reloaded =
            run(daemon.apply_config(&parsed(&config_text("", "[selection]\nfailures = 9\n"))))
                .unwrap();
        assert!(reloaded.changed);
        assert!(!reloaded.xray_restart);
        assert_eq!(reloaded.restart_required, Vec::<String>::new());
        assert_eq!(daemon.restart, Restart::Idle);
        assert_eq!(daemon.applied, before);
        assert_eq!(daemon.selector.settings().failures, 9);
    }

    #[test]
    fn a_deny_removes_nodes_and_restarts_xray_once() {
        let temp = TempDir::new("reload-deny");
        let mut daemon = daemon(&["a"], &temp);
        daemon.load_caches();
        daemon.finished("a", applied(BOTH));
        assert_eq!(daemon.applied_nodes, 2);
        daemon.restart = Restart::Idle;
        let reloaded =
            run(daemon.apply_config(&parsed(&config_text("deny = [\"Two\"]\n", "")))).unwrap();
        assert!(reloaded.xray_restart);
        assert_eq!(daemon.applied_nodes, 1);
        assert_ne!(daemon.restart, Restart::Idle);
    }

    #[test]
    fn a_key_that_needs_a_restart_is_reported_and_kept() {
        let temp = TempDir::new("reload-restart-key");
        let proxy = "[mode]\ntype = \"proxy\"\nlisten = \"127.0.0.1:7890\"\n";
        let mut daemon = daemon_with(&["a"], proxy, &temp);
        let reloaded = run(daemon.apply_config(&parsed(&config_text(
            "",
            "[mode]\ntype = \"proxy\"\nlisten = \"127.0.0.1:9999\"\n",
        ))))
        .unwrap();
        assert_eq!(reloaded.restart_required, ["mode.listen"]);
        assert_eq!(
            daemon.config.mode,
            raycat_config::Mode::Proxy {
                listen: "127.0.0.1:7890".parse().unwrap()
            }
        );
    }

    #[test]
    fn a_broken_file_on_reload_keeps_the_running_config() {
        let temp = TempDir::new("reload-broken");
        let path = temp.path().join("config.toml");
        std::fs::write(&path, "[[subscription\n").unwrap();
        let mut daemon = daemon(&["a"], &temp);
        daemon.file = ConfigFile {
            path: Some(path),
            env: Env::new(),
            root: false,
        };
        let before = daemon.config.clone();
        let error = run(daemon.reload()).unwrap_err();
        assert!(matches!(error, crate::api::Refusal::Invalid(_)));
        assert_eq!(daemon.config, before);
    }

    #[test]
    fn a_patch_is_written_and_applied() {
        let temp = TempDir::new("patch-ok");
        let path = temp.path().join("config.toml");
        std::fs::write(&path, config_text("", "[selection]\nfailures = 3\n")).unwrap();
        let mut daemon = daemon(&["a"], &temp);
        daemon.file = ConfigFile {
            path: Some(path.clone()),
            env: Env::new(),
            root: false,
        };
        let request = raycat_proto::SettingsPatch {
            changes: vec![raycat_proto::SettingChange {
                table: Some("selection".to_owned()),
                subscription: None,
                key: "failures".to_owned(),
                value: raycat_proto::SettingValue::Number(9),
            }],
            dry_run: false,
        };
        let reloaded = run(daemon.patch(request)).unwrap();
        assert!(reloaded.changed);
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("failures = 9")
        );
        assert_eq!(daemon.selector.settings().failures, 9);
    }

    #[test]
    fn a_patch_that_does_not_check_leaves_the_file_alone() {
        let temp = TempDir::new("patch-bad");
        let path = temp.path().join("config.toml");
        let text = config_text("", "[selection]\nfailures = 3\n");
        std::fs::write(&path, &text).unwrap();
        let mut daemon = daemon(&["a"], &temp);
        daemon.file = ConfigFile {
            path: Some(path.clone()),
            env: Env::new(),
            root: false,
        };
        let request = raycat_proto::SettingsPatch {
            changes: vec![raycat_proto::SettingChange {
                table: Some("selection".to_owned()),
                subscription: None,
                key: "failures".to_owned(),
                value: raycat_proto::SettingValue::Text("много".to_owned()),
            }],
            dry_run: false,
        };
        assert!(matches!(
            run(daemon.patch(request)),
            Err(crate::api::Refusal::Invalid(_))
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn a_subscription_is_added_edited_and_removed_through_the_file() {
        let temp = TempDir::new("sub-crud");
        let text = config_text("", "");
        let (mut daemon, path) = file_daemon(&temp, &text);
        let edited = run(daemon.edit_subscription(raycat_proto::SubscriptionEdit {
            name: "a".to_owned(),
            url: Some("https://new.example.com/sub/token7777".to_owned()),
            app: None,
            platform: None,
        }))
        .unwrap();
        assert!(!edited.changed);
        assert_eq!(
            edited.restart_required,
            ["subscription.a: url, app, platform, seed"]
        );
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.contains("token7777"));
        assert!(!written.contains("token1234"));

        let added = run(daemon.add_subscription(raycat_proto::SubscriptionAdd {
            name: "backup".to_owned(),
            url: "https://b.example.com/sub/token9999".to_owned(),
            app: "happ".to_owned(),
            platform: "windows".to_owned(),
        }))
        .unwrap();
        assert!(!added.changed);
        assert_eq!(added.restart_required, ["subscription (состав)"]);
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.contains("name = \"backup\""));
        assert!(written.contains("token9999"));
        assert_eq!(daemon.config.subscriptions.len(), 1);

        let removed = run(daemon.remove_subscription(raycat_proto::SubscriptionRef {
            name: "backup".to_owned(),
        }))
        .unwrap();
        // В файле всё ещё новая ссылка подписки «a»: она применится после перезапуска.
        assert_eq!(
            removed.restart_required,
            ["subscription.a: url, app, platform, seed"]
        );
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(!written.contains("name = \"backup\""));
        assert!(written.contains("name = \"a\""));

        let before = std::fs::read_to_string(&path).unwrap();
        let error = run(daemon.remove_subscription(raycat_proto::SubscriptionRef {
            name: "a".to_owned(),
        }))
        .unwrap_err();
        assert!(matches!(error, Refusal::Invalid(_)), "{error:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    }

    #[test]
    fn invalid_subscription_edits_are_refused_without_touching_the_file() {
        let temp = TempDir::new("sub-invalid");
        let text = config_text("", "");
        let (mut daemon, path) = file_daemon(&temp, &text);
        let error = run(daemon.edit_subscription(raycat_proto::SubscriptionEdit {
            name: "a".to_owned(),
            url: Some("https://new.example.com/sub/token7777".to_owned()),
            app: Some("incy".to_owned()),
            platform: Some("windows".to_owned()),
        }))
        .unwrap_err();
        assert!(matches!(error, Refusal::Invalid(_)), "{error:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        let error = run(daemon.add_subscription(raycat_proto::SubscriptionAdd {
            name: "a".to_owned(),
            url: "https://b.example.com/sub/token9999".to_owned(),
            app: "happ".to_owned(),
            platform: "windows".to_owned(),
        }))
        .unwrap_err();
        assert!(matches!(error, Refusal::Invalid(_)), "{error:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn routing_rules_are_read_and_replaced_live() {
        let temp = TempDir::new("routing-rules");
        let extra = "\n[routing]\nru_direct = true\n\n[[routing.rule]]\ndomains = [\"example.com\"]\naction = \"direct\"\n";
        let mut daemon = daemon_with(&["a"], extra, &temp);
        let path = temp.path().join("config.toml");
        std::fs::write(&path, config_text("", extra)).unwrap();
        daemon.file = ConfigFile {
            path: Some(path.clone()),
            env: Env::new(),
            root: false,
        };
        daemon.load_caches();
        daemon.finished("a", applied(BOTH));
        assert_eq!(daemon.routing_rules().rules.len(), 1);
        assert_eq!(daemon.routing_rules().rules[0].action, "direct");
        let reloaded = run(daemon.set_routing_rules(raycat_proto::RoutingRules {
            rules: vec![
                raycat_proto::RoutingRuleSpec {
                    action: "direct".to_owned(),
                    domains: vec!["example.com".to_owned()],
                    ips: Vec::new(),
                },
                raycat_proto::RoutingRuleSpec {
                    action: "proxy".to_owned(),
                    domains: vec!["*.example.org".to_owned()],
                    ips: vec!["10.0.0.0/8".to_owned()],
                },
            ],
        }))
        .unwrap();
        assert!(reloaded.changed);
        assert!(reloaded.xray_restart);
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.contains("*.example.org"));
        assert!(written.contains("10.0.0.0/8"));
        assert_eq!(daemon.config.routing.rules.len(), 2);
        let before = std::fs::read_to_string(&path).unwrap();
        let error = run(daemon.set_routing_rules(raycat_proto::RoutingRules {
            rules: vec![raycat_proto::RoutingRuleSpec {
                action: "direct".to_owned(),
                domains: vec!["плохой".to_owned()],
                ips: Vec::new(),
            }],
        }))
        .unwrap_err();
        assert!(matches!(error, Refusal::Invalid(_)), "{error:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    }

    #[test]
    fn settings_say_where_each_value_comes_from() {
        let temp = TempDir::new("settings-view");
        let path = temp.path().join("config.toml");
        std::fs::write(&path, config_text("", "[selection]\nfailures = 3\n")).unwrap();
        let mut daemon = daemon(&["a"], &temp);
        daemon.file = ConfigFile {
            path: Some(path),
            env: Env::new(),
            root: false,
        };
        let view = daemon.settings();
        let source = |key: &str| {
            view.items
                .iter()
                .find(|item| item.key == key)
                .map(|item| item.source.clone())
        };
        assert_eq!(source("failures").as_deref(), Some("из файла"));
        assert_eq!(source("ru_direct").as_deref(), Some("по умолчанию"));
        let connections = view
            .items
            .iter()
            .find(|item| item.key == "xhttp_connections")
            .unwrap();
        assert_eq!(
            connections.value,
            raycat_proto::SettingValue::Text(raycat_proto::XHTTP_PROVIDER.to_owned())
        );
        assert_eq!(connections.source, "по умолчанию");
        let json = serde_json::to_string(&view).unwrap();
        assert!(!json.contains("token1234"), "{json}");
    }

    /// Изменение настройки таблицы из запроса `PATCH /v1/settings`.
    fn table_change(table: &str, key: &str, value: SettingValue) -> SettingChange {
        SettingChange {
            table: Some(table.to_owned()),
            subscription: None,
            key: key.to_owned(),
            value,
        }
    }

    /// Демон на временном файле настроек `text`; путь файла возвращается вместе с ним.
    fn file_daemon(temp: &TempDir, text: &str) -> (Daemon, PathBuf) {
        let path = temp.path().join("config.toml");
        std::fs::write(&path, text).unwrap();
        let mut daemon = daemon(&["a"], temp);
        daemon.file = ConfigFile {
            path: Some(path.clone()),
            env: Env::new(),
            root: false,
        };
        (daemon, path)
    }

    fn patch(changes: Vec<SettingChange>, dry_run: bool) -> SettingsPatch {
        SettingsPatch { changes, dry_run }
    }

    #[test]
    fn a_dry_run_says_what_would_change_and_writes_nothing() {
        let temp = TempDir::new("patch-dry");
        let text = config_text("", "[selection]\nfailures = 3\n");
        let (mut daemon, path) = file_daemon(&temp, &text);
        daemon.load_caches();
        daemon.finished("a", applied(BOTH));
        let failures = table_change("selection", "failures", SettingValue::Number(9));
        let reloaded = run(daemon.patch(patch(vec![failures], true))).unwrap();
        assert!(reloaded.changed);
        assert!(!reloaded.xray_restart);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        assert_eq!(daemon.selector.settings().failures, 3);
    }

    #[test]
    fn a_dry_run_reports_the_xray_restart_that_a_deny_would_cause() {
        let temp = TempDir::new("patch-dry-deny");
        let text = config_text("", "");
        let (mut daemon, path) = file_daemon(&temp, &text);
        daemon.load_caches();
        daemon.finished("a", applied(BOTH));
        assert_eq!(daemon.applied_nodes, 2);
        daemon.restart = Restart::Idle;
        let deny = SettingChange {
            table: None,
            subscription: Some("a".to_owned()),
            key: "deny".to_owned(),
            value: SettingValue::Texts(vec!["Two".to_owned()]),
        };
        let reloaded = run(daemon.patch(patch(vec![deny.clone()], true))).unwrap();
        assert!(reloaded.xray_restart);
        assert_eq!(daemon.applied_nodes, 2);
        assert_eq!(daemon.restart, Restart::Idle);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        let real = run(daemon.patch(patch(vec![deny], false))).unwrap();
        assert!(real.xray_restart);
        assert_eq!(daemon.applied_nodes, 1);
    }

    #[test]
    fn a_dry_run_on_a_read_only_file_is_refused_without_changes() {
        let temp = TempDir::new("patch-dry-readonly");
        let text = config_text("", "[selection]\nfailures = 3\n");
        let (mut daemon, path) = file_daemon(&temp, &text);
        let mut readonly = std::fs::metadata(&path).unwrap().permissions();
        readonly.set_readonly(true);
        std::fs::set_permissions(&path, readonly).unwrap();
        let failures = table_change("selection", "failures", SettingValue::Number(9));
        let result = run(daemon.patch(patch(vec![failures], true)));
        let Err(crate::api::Refusal::Unavailable(message)) = result else {
            panic!("файл только для чтения должен давать отказ Unavailable");
        };
        assert!(message.contains("только для чтения"), "{message}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }

    /// Подписки `names` по порядку с комментарием над каждой.
    fn subs_text(names: &[&str]) -> String {
        let mut text = String::new();
        for name in names {
            let _ = write!(
                text,
                "# {name}\n[[subscription]]\nname = \"{name}\"\nurl = \"https://{name}.example.com/sub/token1234\"\napp = \"happ\"\nplatform = \"windows\"\npriority = [\"Two\"]\n\n"
            );
        }
        text
    }

    #[test]
    fn a_new_order_of_the_same_subscriptions_applies_without_a_restart() {
        let temp = TempDir::new("reorder-live");
        let mut daemon = daemon_with(&["a", "b"], "", &temp);
        daemon.load_caches();
        let reversed = Config::from_toml_str(&subs_text(&["b", "a"]), &Env::new()).unwrap();
        let reloaded = run(daemon.apply_config(&reversed)).unwrap();
        assert!(
            reloaded.restart_required.is_empty(),
            "{:?}",
            reloaded.restart_required
        );
        let names: Vec<&str> = daemon.subs.iter().map(|sub| sub.source.name()).collect();
        assert_eq!(names, ["b", "a"]);
        assert_eq!(daemon.config.subscriptions[0].name, "b");
    }

    #[test]
    fn a_patch_moves_the_subscription_block_in_the_file_and_keeps_its_comment() {
        let temp = TempDir::new("reorder-file");
        let mut daemon = daemon_with(&["a", "b"], "", &temp);
        let path = temp.path().join("config.toml");
        std::fs::write(&path, subs_text(&["a", "b"])).unwrap();
        daemon.file = ConfigFile {
            path: Some(path.clone()),
            env: Env::new(),
            root: false,
        };
        let mut place = table_change("", "position", SettingValue::Number(0));
        place.table = None;
        place.subscription = Some("b".to_owned());
        let reloaded = run(daemon.patch(patch(vec![place], false))).unwrap();
        assert!(
            reloaded.restart_required.is_empty(),
            "{:?}",
            reloaded.restart_required
        );
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(
            written.starts_with("# b\n[[subscription]]\nname = \"b\""),
            "{written}"
        );
        assert!(
            written.contains("# a\n[[subscription]]\nname = \"a\""),
            "{written}"
        );
        assert_eq!(daemon.config.subscriptions[0].name, "b");
        let names: Vec<&str> = daemon.subs.iter().map(|sub| sub.source.name()).collect();
        assert_eq!(names, ["b", "a"]);
    }

    fn tag_of(daemon: &Daemon, id: &str) -> String {
        daemon
            .selector
            .snapshot(selection::now())
            .nodes
            .iter()
            .find(|node| node.id == id)
            .map(|node| node.tag.clone())
            .unwrap()
    }

    fn check_at(tag: &str, secs: u64, alive: bool) -> Health {
        Health {
            tag: tag.to_owned(),
            alive,
            latency_ms: 31,
            checked_at: Duration::from_secs(secs),
            error: None,
        }
    }

    #[test]
    fn a_node_shows_its_protocol_and_checks_but_not_the_server_address() {
        let temp = TempDir::new("node-details");
        let mut daemon = daemon(&["a"], &temp);
        daemon.load_caches();
        daemon.finished("a", applied(ONE));
        let tag = tag_of(&daemon, "a/One");
        let failed = Health {
            error: Some("dial tcp 203.0.113.5:8388: i/o timeout (secret)".to_owned()),
            ..check_at(&tag, 100, false)
        };
        daemon.record_checks(std::slice::from_ref(&failed));
        let _ = daemon
            .selector
            .step(selection::now(), std::slice::from_ref(&failed));
        let view = daemon.nodes_view();
        let node = view.nodes.iter().find(|node| node.id == "a/One").unwrap();
        assert_eq!(node.protocol.as_deref(), Some("shadowsocks"));
        assert_eq!(node.transport.as_deref(), Some("tcp"));
        assert_eq!(node.security.as_deref(), Some("none"));
        assert_eq!(node.checks.len(), 1);
        let error = node.last_error.clone().unwrap();
        assert!(error.contains("i/o timeout"));
        let json = serde_json::to_string(&view).unwrap();
        for hidden in ["203.0.113.5", "8388", "secret"] {
            assert!(
                !json.contains(hidden),
                "в ответ API попал адрес, порт или пароль"
            );
        }
    }

    #[test]
    fn a_node_keeps_its_checks_through_a_reorder_and_loses_them_when_it_goes() {
        let temp = TempDir::new("node-history-life");
        let mut daemon = daemon_with(&["a", "b"], "", &temp);
        daemon.load_caches();
        daemon.finished("a", applied(ONE));
        daemon.finished("b", applied(TWO));
        let tag = tag_of(&daemon, "a/One");
        daemon.record_checks(&[check_at(&tag, 10, true)]);
        let reversed = Config::from_toml_str(&subs_text(&["b", "a"]), &Env::new()).unwrap();
        run(daemon.apply_config(&reversed)).unwrap();
        let tag = tag_of(&daemon, "a/One");
        daemon.record_checks(&[check_at(&tag, 20, true)]);
        assert_eq!(daemon.checks.of("a/One").len(), 2);
        daemon.finished("a", applied(TWO));
        assert_eq!(daemon.checks.of("a/One").len(), 0);
    }

    fn mark_in_flight(daemon: &mut Daemon, name: &str) {
        if let Some(sub) = daemon.subs.iter_mut().find(|sub| sub.source.name() == name) {
            sub.in_flight = true;
        }
    }

    fn sub_named<'a>(daemon: &'a Daemon, name: &str) -> &'a Sub {
        daemon
            .subs
            .iter()
            .find(|sub| sub.source.name() == name)
            .unwrap()
    }

    #[test]
    fn an_update_that_ends_after_a_reorder_lands_in_its_own_subscription() {
        let temp = TempDir::new("finished-reorder");
        let mut daemon = daemon_with(&["a", "b"], "", &temp);
        daemon.load_caches();
        let (reply, mut answer) = oneshot::channel();
        daemon.start_update(Some("a"), reply);
        mark_in_flight(&mut daemon, "a");
        let reversed = Config::from_toml_str(&subs_text(&["b", "a"]), &Env::new()).unwrap();
        run(daemon.apply_config(&reversed)).unwrap();
        assert_eq!(daemon.subs[0].source.name(), "b");
        daemon.finished("a", applied(ONE));
        assert_eq!(sub_named(&daemon, "a").nodes.len(), 1);
        let b = sub_named(&daemon, "b");
        assert_eq!(b.nodes.len(), 0);
        assert!(!b.in_flight);
        assert_eq!(b.failures, 0);
        let Ok(Ok(updates)) = answer.try_recv() else {
            panic!("ответ на обновление «a» не пришёл");
        };
        assert_eq!(updates.results.len(), 1);
        assert_eq!(updates.results[0].subscription, "a");
    }

    #[test]
    fn a_result_for_a_removed_subscription_is_dropped_quietly() {
        let temp = TempDir::new("finished-removed");
        let mut daemon = daemon_with(&["a", "b"], "", &temp);
        daemon.load_caches();
        daemon.finished("zzz", applied(ONE));
        assert_eq!(sub_named(&daemon, "a").nodes.len(), 0);
        assert_eq!(sub_named(&daemon, "b").nodes.len(), 0);
    }

    #[test]
    fn a_reorder_with_refused_firewall_rules_changes_neither_order_nor_config() {
        let temp = TempDir::new("reorder-refused");
        let mut daemon = daemon_with(&["a", "b"], "[mode]\ntype = \"gateway\"\n", &temp);
        daemon.rules_refusal = Some("правила перехвата не заменены (тест)");
        let before = daemon.config.clone();
        let text = format!(
            "{}[mode]\ntype = \"gateway\"\nkill_switch = false\n",
            subs_text(&["b", "a"])
        );
        let changed = Config::from_toml_str(&text, &Env::new()).unwrap();
        assert!(matches!(
            run(daemon.apply_config(&changed)),
            Err(Refusal::Unavailable(_))
        ));
        let names: Vec<&str> = daemon.subs.iter().map(|sub| sub.source.name()).collect();
        assert_eq!(names, ["a", "b"]);
        assert_eq!(daemon.config, before);
    }

    #[test]
    fn as_provider_takes_the_connections_key_out_of_the_file() {
        let temp = TempDir::new("patch-provider");
        let text = config_text("", "[xray]\nxhttp_connections = 4\n");
        let (mut daemon, path) = file_daemon(&temp, &text);
        let provider = SettingValue::Text(XHTTP_PROVIDER.to_owned());
        let choice = table_change("xray", "xhttp_connections", provider);
        run(daemon.patch(patch(vec![choice], false))).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(!written.contains("\nxhttp_connections = 4"), "{written}");
        assert!(daemon.config.xray.xhttp_connections.is_none());
        let view = daemon.settings();
        let item = view
            .items
            .iter()
            .find(|item| item.key == "xhttp_connections")
            .unwrap();
        assert_eq!(item.source, "по умолчанию");
    }

    #[test]
    fn a_cleared_mask_takes_its_key_out_of_the_file() {
        let temp = TempDir::new("patch-cleared-mask");
        let text = config_text("deny = [\"Two\"]\n", "");
        let (mut daemon, path) = file_daemon(&temp, &text);
        daemon.load_caches();
        daemon.finished("a", applied(BOTH));
        let cleared = SettingChange {
            table: None,
            subscription: Some("a".to_owned()),
            key: "deny".to_owned(),
            value: SettingValue::Texts(Vec::new()),
        };
        run(daemon.patch(patch(vec![cleared], false))).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(!written.contains("deny = []"), "{written}");
        assert!(written.contains("# deny = [\"Two\"]"), "{written}");
        assert!(written.contains("priority = [\"Two\"]"), "{written}");
        let deny_empty = daemon.config.subscriptions[0].deny.is_empty();
        assert!(deny_empty);
        assert_eq!(daemon.applied_nodes, 2);
    }
    #[test]
    fn reload_refuses_when_xray_config_cannot_be_compiled_or_written() {
        let temp = TempDir::new("reconcile-refusal");
        let (mut daemon, _path) = file_daemon(&temp, &config_text("", ""));
        daemon.load_caches();
        daemon.finished("a", applied(BOTH));
        assert!(daemon.applied.is_some());
        let error =
            run(daemon.apply_config(&parsed(&config_text("deny = [\"One\", \"Two\"]\n", ""))))
                .unwrap_err();
        assert!(matches!(error, Refusal::Invalid(_)), "{error:?}");

        let temp = TempDir::new("reconcile-write-refusal");
        let (mut daemon, _path) = file_daemon(&temp, &config_text("", ""));
        daemon.load_caches();
        daemon.finished("a", applied(BOTH));
        daemon.restart = Restart::Idle;
        let before = daemon.applied.clone();
        let xray_file = temp.path().join("xray.json");
        std::fs::remove_file(&xray_file).unwrap();
        std::fs::create_dir(&xray_file).unwrap();
        let error =
            run(daemon.apply_config(&parsed(&config_text("deny = [\"Two\"]\n", "")))).unwrap_err();
        assert!(matches!(error, Refusal::Unavailable(_)), "{error:?}");
        assert_eq!(daemon.applied, before);
        assert_eq!(daemon.restart, Restart::Idle);
    }

    #[test]
    fn patching_priority_updates_selection_even_when_xray_json_is_unchanged() {
        let temp = TempDir::new("patch-priority");
        let (mut daemon, _path) = file_daemon(&temp, &config_text("", ""));
        daemon.load_caches();
        daemon.finished("a", applied(BOTH));
        daemon.restart = Restart::Idle;
        let before = daemon.applied.clone();
        let priority = SettingChange {
            table: None,
            subscription: Some("a".to_owned()),
            key: "priority".to_owned(),
            value: SettingValue::Texts(vec!["One".to_owned()]),
        };
        let reloaded = run(daemon.patch(patch(vec![priority], false))).unwrap();
        assert!(reloaded.changed);
        assert!(!reloaded.xray_restart);
        assert_eq!(daemon.applied, before);
        assert_eq!(daemon.restart, Restart::Idle);
        assert_eq!(choice(&mut daemon).as_deref(), Some("a/One"));
    }

    #[test]
    fn exits_are_applied_live_and_their_ports_are_reserved() {
        let temp = TempDir::new("exit-reload");
        let mut daemon = daemon(&["a"], &temp);
        daemon.load_caches();
        daemon.finished("a", applied(BOTH));
        daemon.restart = Restart::Idle;
        let before = daemon.applied.clone();
        let exits =
            "\n[[exit]]\nname = \"media\"\nlisten = \"127.0.0.1:7891\"\nsubscription = \"a\"\n";
        let reloaded = run(daemon.apply_config(&parsed(&config_text("", exits)))).unwrap();
        assert!(reloaded.changed);
        assert!(reloaded.xray_restart);
        assert_eq!(daemon.config.exits.len(), 1);
        assert_ne!(daemon.applied, before);
        assert!(plan::reserved_ports(&daemon.config).contains(&7891));
        let json: serde_json::Value =
            serde_json::from_slice(daemon.applied.as_deref().unwrap()).unwrap();
        assert_eq!(json["inbounds"][1]["tag"], "exit-0-in");
    }

    #[test]
    fn speed_measurements_are_saved_and_loaded_into_selection() {
        let temp = TempDir::new("speed-load");
        let store = Store::open(temp.path().to_path_buf()).unwrap();
        store
            .save_speed(
                "a/One",
                crate::store::StoredSpeed {
                    bits_per_sec: 95_300_000,
                    measured_at: 100,
                },
            )
            .unwrap();
        let mut daemon = daemon(&["a"], &temp);
        daemon.load_caches();
        daemon.finished("a", applied(BOTH));
        let snapshot = daemon.selector.snapshot(selection::now());
        let node = snapshot
            .nodes
            .iter()
            .find(|node| node.id == "a/One")
            .unwrap();
        assert_eq!(node.speed_bps, Some(95_300_000));
        assert_eq!(node.speed_at, Some(100));
        let view = daemon.nodes_view();
        let api_node = view.nodes.iter().find(|node| node.id == "a/One").unwrap();
        assert_eq!(api_node.speed_bps, Some(95_300_000));
        assert_eq!(api_node.speed_at, Some(100));

        let measured_at = selection::now();
        let (reply, mut acked) = oneshot::channel();
        daemon.finish_speedtest(
            None,
            Some(SpeedSample {
                id: "a/Two".to_owned(),
                bits_per_sec: 42_000_000,
                measured_at,
            }),
            reply,
        );
        assert!(acked.try_recv().is_ok());
        assert!(!daemon.speedtest_active);
        let saved = daemon.store.load_speeds();
        let two = saved.get("a/Two").unwrap();
        assert_eq!(two.bits_per_sec, 42_000_000);
        assert_eq!(two.measured_at, measured_at.as_secs());
        let snapshot = daemon.selector.snapshot(selection::now());
        let node = snapshot
            .nodes
            .iter()
            .find(|node| node.id == "a/Two")
            .unwrap();
        assert_eq!(node.speed_bps, Some(42_000_000));
    }

    #[test]
    fn speed_preferences_apply_live_through_patch_and_show_in_settings() {
        let temp = TempDir::new("speed-patch");
        let (mut daemon, path) = file_daemon(&temp, &config_text("", ""));
        daemon.load_caches();
        daemon.finished("a", applied(BOTH));
        let changes = vec![
            SettingChange {
                table: Some("selection".to_owned()),
                subscription: None,
                key: "prefer_speed".to_owned(),
                value: SettingValue::Bool(false),
            },
            SettingChange {
                table: Some("selection".to_owned()),
                subscription: None,
                key: "speed_ttl".to_owned(),
                value: SettingValue::Text("2h".to_owned()),
            },
        ];
        let reloaded = run(daemon.patch(patch(changes, false))).unwrap();
        assert!(reloaded.changed);
        assert!(!reloaded.xray_restart);
        assert_eq!(reloaded.restart_required, Vec::<String>::new());
        let settings = daemon.selector.settings();
        assert!(!settings.prefer_speed);
        assert_eq!(settings.speed_ttl, Duration::from_secs(2 * 3_600));
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.contains("prefer_speed = false"));
        assert!(written.contains("speed_ttl = \"2h\""));
        let view = daemon.settings();
        let speed = view
            .items
            .iter()
            .find(|item| item.key == "speed_ttl")
            .unwrap();
        assert_eq!(speed.value, SettingValue::Text("2h".to_owned()));
        assert_eq!(speed.source, "из файла");
        let prefer = view
            .items
            .iter()
            .find(|item| item.key == "prefer_speed")
            .unwrap();
        assert_eq!(prefer.value, SettingValue::Bool(false));
    }

    #[test]
    fn a_reload_during_a_speedtest_keeps_the_temporary_pin() {
        let temp = TempDir::new("speedtest-pin-reload");
        let (mut daemon, _path) =
            file_daemon(&temp, &config_text("", "[selection]\npin = \"a/Two\"\n"));
        daemon.load_caches();
        daemon.finished("a", applied(BOTH));
        daemon.speedtest_active = true;
        let temporary = PinTarget {
            subscription: "a".to_owned(),
            node: "One".to_owned(),
        };
        daemon.selector.set_pin(Some(temporary.clone()));
        let failures = SettingChange {
            table: Some("selection".to_owned()),
            subscription: None,
            key: "failures".to_owned(),
            value: SettingValue::Number(9),
        };
        run(daemon.patch(patch(vec![failures.clone()], false))).unwrap();
        assert_eq!(daemon.selector.settings().pin.as_ref(), Some(&temporary));

        daemon.speedtest_active = false;
        let next_failures = SettingChange {
            value: SettingValue::Number(10),
            ..failures
        };
        run(daemon.patch(patch(vec![next_failures], false))).unwrap();
        assert_eq!(
            daemon.selector.settings().pin,
            Some(PinTarget {
                subscription: "a".to_owned(),
                node: "Two".to_owned()
            })
        );
    }

    #[test]
    fn changing_update_interval_reschedules_idle_and_in_flight_subscriptions() {
        let temp = TempDir::new("interval-reload");
        let (mut daemon, _path) =
            file_daemon(&temp, &config_text("update_interval = \"12h\"\n", ""));
        daemon.load_caches();
        daemon.finished("a", applied(BOTH));
        let before = now_unix();
        let reloaded =
            run(daemon.apply_config(&parsed(&config_text("update_interval = \"10m\"\n", ""))))
                .unwrap();
        assert!(!reloaded.xray_restart);
        let sub = sub_named(&daemon, "a");
        let next = sub.next_update.unwrap();
        assert!(
            (before + 590..=after_seconds() + 610).contains(&next),
            "next_update={next} before={before}"
        );
        let wait = sub.due.unwrap().saturating_duration_since(Instant::now());
        assert!(wait <= Duration::from_secs(610), "{wait:?}");
        assert!(wait >= Duration::from_secs(580), "{wait:?}");

        let temp = TempDir::new("interval-in-flight");
        let (mut daemon, _path) =
            file_daemon(&temp, &config_text("update_interval = \"12h\"\n", ""));
        daemon.load_caches();
        daemon.finished("a", applied(BOTH));
        daemon
            .store
            .save_state(
                "a",
                &crate::store::SubState {
                    next_update: now_unix() + 12 * 3_600,
                    ..Default::default()
                },
            )
            .unwrap();
        mark_in_flight(&mut daemon, "a");
        if let Some(sub) = daemon.subs.iter_mut().find(|sub| sub.source.name() == "a") {
            sub.due = None;
        }
        run(daemon.apply_config(&parsed(&config_text("update_interval = \"10m\"\n", "")))).unwrap();
        let before_finish = now_unix();
        daemon.finished("a", applied(BOTH));
        let sub = sub_named(&daemon, "a");
        let next = sub.next_update.unwrap();
        assert!(
            next >= before_finish + 590 && next <= after_seconds() + 610,
            "старый next_in перетёр новый интервал: {next}"
        );
        let wait = sub.due.unwrap().saturating_duration_since(Instant::now());
        assert!(wait <= Duration::from_secs(610), "{wait:?}");
        let stored = daemon.store.load("a").0.next_update;
        assert!(
            stored >= before_finish + 590,
            "на диске старый срок: {stored}"
        );
    }

    fn after_seconds() -> u64 {
        now_unix()
    }

    #[test]
    fn a_duplicate_id_pin_selects_the_second_same_named_node() {
        let dupes = "ss://aes-128-gcm:secret@203.0.113.5:8388#Two\nss://aes-128-gcm:secret@203.0.113.6:8388#Two\n";
        let temp = TempDir::new("duplicate-pin");
        let mut daemon = daemon(&["a"], &temp);
        daemon.load_caches();
        daemon.finished("a", applied(dupes));
        let second_tag = tag_of(&daemon, "a/Two (2)");
        assert_ne!(second_tag, tag_of(&daemon, "a/Two"));
        let pinned = daemon.set_pin(Some("a/Two (2)")).unwrap();
        assert_eq!(pinned.node.as_deref(), Some("a/Two (2)"));
        assert_eq!(
            daemon.store.load_pin(),
            StoredPin::Node("a/Two (2)".to_owned())
        );
        assert_eq!(choice(&mut daemon).as_deref(), Some("a/Two (2)"));
        let snapshot = daemon.selector.snapshot(selection::now());
        let pinned_ids: Vec<&str> = snapshot
            .nodes
            .iter()
            .filter(|node| node.pinned)
            .map(|node| node.id.as_str())
            .collect();
        assert_eq!(pinned_ids, ["a/Two (2)"]);
        assert_eq!(daemon.selector.current(), Some(second_tag.as_str()));
        assert_eq!(daemon.status().node.unwrap().id, "a/Two (2)");
    }

    #[test]
    fn a_speedtest_by_duplicate_id_pins_the_matching_node() {
        let dupes = "ss://aes-128-gcm:secret@203.0.113.5:8388#Two\nss://aes-128-gcm:secret@203.0.113.6:8388#Two\n";
        let temp = TempDir::new("duplicate-speedtest");
        let mut daemon = daemon(&["a"], &temp);
        daemon.load_caches();
        daemon.finished("a", applied(dupes));
        let second_tag = tag_of(&daemon, "a/Two (2)");
        assert_eq!(
            daemon.speedtest_node(Some("a/Two (2)")).unwrap().tag,
            second_tag
        );
        let request = raycat_proto::SpeedtestRequest {
            node: Some("a/Two (2)".to_owned()),
            size: 1_000_000,
            streams: Some(1),
            url: None,
        };
        let (reply, _answer) = oneshot::channel();
        run(async {
            daemon.start_speedtest(request, reply);
        });
        assert_eq!(
            daemon.selector.settings().pin,
            Some(PinTarget {
                subscription: "a".to_owned(),
                node: "Two (2)".to_owned()
            })
        );
        let decision = daemon.selector.step(selection::now(), &[]);
        assert_eq!(decision.selected_id.as_deref(), Some("a/Two (2)"));
        assert_eq!(decision.selected.as_deref(), Some(second_tag.as_str()));
    }

    #[test]
    fn netfilter_operations_are_serialized_and_timeout_keeps_the_queue() {
        run(async {
            let netfilter = Netfilter::new();
            let started = Arc::new(AtomicBool::new(false));
            let release_started = Arc::clone(&started);
            let (release, waiting) = mpsc::channel::<()>();
            let first = {
                let netfilter = netfilter.clone();
                tokio::spawn(async move {
                    netfilter
                        .run("первая", Duration::from_secs(5), move |_| {
                            release_started.store(true, Ordering::SeqCst);
                            let _ = waiting.recv_timeout(Duration::from_secs(5));
                            Ok(())
                        })
                        .await
                })
            };
            for _ in 0..200 {
                if started.load(Ordering::SeqCst) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(started.load(Ordering::SeqCst));

            let second_ran = Arc::new(AtomicBool::new(false));
            let ran = Arc::clone(&second_ran);
            let second = netfilter
                .run("вторая", Duration::from_millis(100), move |_| {
                    ran.store(true, Ordering::SeqCst);
                    Ok(())
                })
                .await;
            assert!(second.is_err());
            assert!(
                !second_ran.load(Ordering::SeqCst),
                "вторая операция не должна была начаться при занятой очереди"
            );
            let _ = release.send(());
            first.await.unwrap().unwrap();
            assert_eq!(
                netfilter
                    .run("третья", Duration::from_secs(1), |_| Ok(7))
                    .await
                    .unwrap(),
                7
            );
        });
    }

    #[test]
    fn a_timed_out_netfilter_task_keeps_the_gate_until_it_finishes() {
        run(async {
            let netfilter = Netfilter::new();
            let (release, waiting) = mpsc::channel::<()>();
            let started = Arc::new(AtomicBool::new(false));
            let started_job = Arc::clone(&started);
            let result = netfilter
                .run("долгая", Duration::from_millis(100), move |_| {
                    started_job.store(true, Ordering::SeqCst);
                    let _ = waiting.recv_timeout(Duration::from_secs(5));
                    Ok(())
                })
                .await;
            assert!(result.is_err(), "операция должна была истечь по сроку");
            assert!(started.load(Ordering::SeqCst));
            let during = netfilter
                .run("после-таймаута", Duration::from_millis(80), |_| Ok(()))
                .await;
            assert!(
                during.is_err(),
                "новая операция не должна начинаться, пока жива прежняя"
            );
            let _ = release.send(());
            let mut done = false;
            for _ in 0..100 {
                if netfilter
                    .run("проверка", Duration::from_millis(100), |_| Ok(9))
                    .await
                    .is_ok()
                {
                    done = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(done, "очередь не освободилась после завершения задачи");
        });
    }

    #[test]
    fn guard_schedule_uses_the_configured_lan_refresh_interval() {
        let temp = TempDir::new("guard-schedule");
        let mut daemon = daemon(&["a"], &temp);
        let rules = Rules::default();
        daemon.gateway = Some(rules.clone());
        let now = Instant::now();
        daemon.next_guard = now + Duration::from_secs(10);
        daemon.next_lan_check = now + Duration::from_secs(200);

        assert_eq!(daemon.guard_due(now), None);
        assert_eq!(daemon.next_guard, now + Duration::from_secs(10));

        let due = now + Duration::from_secs(10);
        assert_eq!(daemon.guard_due(due), Some((rules.clone(), false)));
        assert_eq!(daemon.next_guard, due + gateway::GUARD_INTERVAL);
        assert_eq!(daemon.next_lan_check, now + Duration::from_secs(200));

        daemon.lan_refresh_interval = Duration::from_secs(7);
        daemon.next_guard = now;
        daemon.next_lan_check = now;
        let after = now + Duration::from_secs(1);
        assert_eq!(daemon.guard_due(after), Some((rules, true)));
        assert_eq!(
            daemon.next_lan_check,
            after + Duration::from_secs(7),
            "интервал пересчёта локальной сети должен браться из поля"
        );
        assert_eq!(daemon.next_guard, after + gateway::GUARD_INTERVAL);
    }

    #[test]
    fn guard_schedule_postpones_a_check_while_the_previous_task_is_running() {
        let temp = TempDir::new("guard-busy");
        let mut daemon = daemon(&["a"], &temp);
        run(async {
            daemon.gateway = Some(Rules::default());
            daemon.guard_task = Some(tokio::spawn(async {
                std::future::pending::<GuardResult>().await
            }));
            let now = Instant::now();
            daemon.next_guard = now;
            daemon.next_lan_check = now;
            assert_eq!(daemon.guard_due(now), None);
            assert_eq!(daemon.next_guard, now + GUARD_RETRY);
            assert_eq!(daemon.next_lan_check, now);
            if let Some(handle) = daemon.guard_task.take() {
                handle.abort();
            }
        });
    }

    #[test]
    fn guard_job_times_out_keeps_the_task_and_allows_a_retry() {
        let temp = TempDir::new("guard-job-timeout");
        let mut daemon = daemon(&["a"], &temp);
        let (release, waiting) = mpsc::channel::<()>();
        let late_rules = Rules {
            kill_switch: true,
            ..Rules::default()
        };
        let job_rules = late_rules.clone();
        run(async {
            let started = Arc::new(AtomicBool::new(false));
            let job_started = Arc::clone(&started);
            daemon
                .guard_job(Duration::from_millis(80), move |permit, _deadline| {
                    let _permit = permit;
                    job_started.store(true, Ordering::SeqCst);
                    let _ = waiting.recv_timeout(Duration::from_secs(5));
                    (Latch::default(), job_rules, None)
                })
                .await;
            for _ in 0..200 {
                if started.load(Ordering::SeqCst) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(started.load(Ordering::SeqCst));
            assert!(daemon.guard_task.is_some());

            // Пока tracking-задача жива, повторный запуск не создаёт вторую.
            let reran = Arc::new(AtomicBool::new(false));
            let second = Arc::clone(&reran);
            daemon
                .guard_job(Duration::from_millis(50), move |_permit, _deadline| {
                    second.store(true, Ordering::SeqCst);
                    (Latch::default(), Rules::default(), None)
                })
                .await;
            assert!(!reran.load(Ordering::SeqCst));

            let _ = release.send(());
            for _ in 0..200 {
                daemon.drain_guard().await;
                if daemon.guard_task.is_none() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(daemon.guard_task.is_none());
            assert_eq!(daemon.gateway, Some(late_rules.clone()));

            // После завершения задачи следующий guard снова запускается.
            let next_rules = Rules {
                kill_switch: false,
                ..Rules::default()
            };
            let job_rules = next_rules.clone();
            daemon
                .guard_job(Duration::from_secs(1), move |permit, _deadline| {
                    let _permit = permit;
                    (Latch::default(), job_rules, None)
                })
                .await;
            assert_eq!(daemon.gateway, Some(next_rules));
            assert!(daemon.guard_task.is_none());
        });
    }

    #[test]
    fn guard_job_reports_a_busy_netfilter_queue_without_running_the_job() {
        let temp = TempDir::new("guard-job-busy");
        let mut daemon = daemon(&["a"], &temp);
        run(async {
            let _held = daemon.netfilter.gate.clone().lock_owned().await;
            let before = tokio::time::Instant::now();
            daemon
                .guard_job(Duration::from_millis(50), |_permit, _deadline| {
                    panic!("задача не должна запускаться при занятой очереди")
                })
                .await;
            assert!(daemon.guard_task.is_none());
            assert!(daemon.next_guard >= before + Duration::from_millis(40));
        });
    }

    #[test]
    fn a_guard_result_that_finishes_late_is_applied() {
        let temp = TempDir::new("guard-late");
        let mut daemon = daemon(&["a"], &temp);
        daemon.gateway = Some(Rules::default());
        let late_rules = Rules {
            kill_switch: false,
            ..Rules::default()
        };
        let rules = late_rules.clone();
        run(async {
            daemon.guard_task = Some(tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(30)).await;
                (Latch::default(), rules, None)
            }));
            daemon.drain_guard().await;
            assert!(daemon.guard_task.is_some());
            tokio::time::sleep(Duration::from_millis(50)).await;
            daemon.drain_guard().await;
            assert!(daemon.guard_task.is_none());
        });
        assert_eq!(daemon.gateway, Some(late_rules));
    }
    #[test]
    fn apply_config_reconcile_failure_rolls_back_runtime_and_gateway() {
        let temp = TempDir::new("apply-rollback");
        let mut daemon = daemon_with(
            &["a", "b"],
            "[mode]\ntype = \"gateway\"\nkill_switch = true\n",
            &temp,
        );
        daemon.gateway_test = GatewayTest::Stub;
        daemon.load_caches();
        daemon.finished("a", applied(ONE));
        daemon.finished("b", applied(TWO));
        daemon.restart = Restart::Idle;
        daemon.shared.set_xray_pin(Some("node-old".to_owned()));
        daemon.pinned_in_xray = Some("node-old".to_owned());
        let before_config = daemon.config.clone();
        let before_gateway = daemon.gateway.clone();
        let before_applied = daemon.applied.clone();
        let before_settings = daemon.selector.settings().clone();
        let before_next_select = daemon.next_select;
        let before_pin = daemon.shared.xray_pin();
        let before_order: Vec<String> = daemon
            .subs
            .iter()
            .map(|sub| sub.source.name().to_owned())
            .collect();
        let before_sources: Vec<_> = daemon
            .subs
            .iter()
            .map(|sub| sub.source.config().clone())
            .collect();
        let before_nodes = daemon.node_details.clone();

        let xray_file = temp.path().join("xray.json");
        std::fs::remove_file(&xray_file).unwrap();
        std::fs::create_dir(&xray_file).unwrap();

        let mut text = subs_text(&["b", "a"]);
        text = text.replacen(
            "priority = [\"Two\"]\n",
            "priority = [\"Two\"]\ndeny = [\"One\"]\n",
            1,
        );
        text.push_str(
            "[selection]\nfailures = 9\n\n[mode]\ntype = \"gateway\"\nkill_switch = false\n",
        );
        let next = Config::from_toml_str(&text, &Env::new()).unwrap();
        let error = run(daemon.apply_config(&next)).unwrap_err();
        assert!(
            matches!(&error, Refusal::Unavailable(text) if text.contains("не удалось записать конфиг xray")),
            "{error:?}"
        );

        assert_eq!(daemon.config, before_config);
        assert_eq!(daemon.gateway, before_gateway);
        assert_eq!(daemon.applied, before_applied);
        assert_eq!(daemon.selector.settings(), &before_settings);
        assert_eq!(daemon.next_select, before_next_select);
        assert_eq!(daemon.restart, Restart::Idle);
        assert_eq!(daemon.node_details, before_nodes);
        assert_eq!(daemon.shared.xray_pin(), before_pin);
        assert_eq!(daemon.pinned_in_xray.as_deref(), Some("node-old"));
        let order: Vec<String> = daemon
            .subs
            .iter()
            .map(|sub| sub.source.name().to_owned())
            .collect();
        assert_eq!(order, before_order);
        let sources: Vec<_> = daemon
            .subs
            .iter()
            .map(|sub| sub.source.config().clone())
            .collect();
        assert_eq!(sources, before_sources);
    }

    #[test]
    fn patch_reports_saved_but_not_applied_and_keeps_previous_runtime() {
        let temp = TempDir::new("patch-rollback");
        let (mut daemon, path) = file_daemon(&temp, &config_text("", ""));
        daemon.load_caches();
        daemon.finished("a", applied(BOTH));
        daemon.restart = Restart::Idle;
        let before_config = daemon.config.clone();
        let before_applied = daemon.applied.clone();
        let before_settings = daemon.selector.settings().clone();
        let xray_file = temp.path().join("xray.json");
        std::fs::remove_file(&xray_file).unwrap();
        std::fs::create_dir(&xray_file).unwrap();

        let deny = SettingChange {
            table: None,
            subscription: Some("a".to_owned()),
            key: "deny".to_owned(),
            value: SettingValue::Texts(vec!["Two".to_owned()]),
        };
        let error = run(daemon.patch(patch(vec![deny], false))).unwrap_err();
        let Refusal::Unavailable(text) = error else {
            panic!("ожидался отказ Unavailable");
        };
        assert!(text.starts_with("сохранено, но не применено:"), "{text}");
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("deny = [\"Two\"]")
        );
        assert_eq!(daemon.config, before_config);
        assert_eq!(daemon.applied, before_applied);
        assert_eq!(daemon.selector.settings(), &before_settings);
        assert_eq!(daemon.restart, Restart::Idle);
    }

    #[test]
    fn finishing_a_speedtest_uses_the_current_pin_not_the_captured_one() {
        let temp = TempDir::new("speedtest-pin-finish");
        let (mut daemon, _path) =
            file_daemon(&temp, &config_text("", "[selection]\npin = \"a/Two\"\n"));
        daemon.load_caches();
        daemon.finished("a", applied(BOTH));
        daemon.speedtest_active = true;
        let temporary = PinTarget {
            subscription: "a".to_owned(),
            node: "One".to_owned(),
        };
        daemon.selector.set_pin(Some(temporary.clone()));
        let next = parsed(&config_text("", "[selection]\npin = \"a/One\"\n"));
        run(daemon.apply_config(&next)).unwrap();
        assert_eq!(daemon.selector.settings().pin, Some(temporary));

        let stale = Some(PinTarget {
            subscription: "a".to_owned(),
            node: "Two".to_owned(),
        });
        let (ack, mut done) = oneshot::channel();
        daemon.finish_speedtest(stale, None, ack);
        assert!(done.try_recv().is_ok());
        assert_eq!(
            daemon.selector.settings().pin,
            Some(PinTarget {
                subscription: "a".to_owned(),
                node: "One".to_owned(),
            })
        );
    }

    #[test]
    fn a_failed_speedtest_returns_to_the_previously_selected_node() {
        let temp = TempDir::new("speedtest-previous-selection");
        let mut daemon = daemon(&["a"], &temp);
        daemon.load_caches();
        daemon.finished("a", applied(BOTH));
        let previous = daemon
            .selector
            .step(selection::now(), &[])
            .selected_id
            .unwrap();
        assert_eq!(previous, "a/Two");
        daemon.speedtest_active = true;
        daemon.speedtest_previous_selection = Some(previous.clone());
        daemon.selector.set_pin(Some(PinTarget {
            subscription: "a".to_owned(),
            node: "One".to_owned(),
        }));
        let _ = daemon.selector.step(selection::now(), &[]);
        assert_eq!(daemon.selector.current_id(), Some("a/One"));

        let (ack, mut done) = oneshot::channel();
        daemon.finish_speedtest(None, None, ack);
        assert!(done.try_recv().is_ok());
        assert_eq!(daemon.selector.settings().pin, None);
        assert_eq!(daemon.selector.current_id(), Some(previous.as_str()));
    }

    #[test]
    fn a_config_change_clears_the_stale_xray_pin() {
        let temp = TempDir::new("reconcile-clears-xray-pin");
        let mut daemon = daemon(&["a"], &temp);
        daemon.load_caches();
        daemon.finished("a", applied(BOTH));
        daemon.shared.set_xray_pin(Some("node-001-main".to_owned()));
        daemon.pinned_in_xray = Some("node-001-main".to_owned());
        let reloaded =
            run(daemon.apply_config(&parsed(&config_text("deny = [\"Two\"]\n", "")))).unwrap();
        assert!(reloaded.xray_restart);
        assert_eq!(daemon.shared.xray_pin(), None);
        assert_eq!(daemon.pinned_in_xray, None);
    }

    #[test]
    fn apply_config_reuses_lan_rules_when_the_lan_section_did_not_change() {
        let temp = TempDir::new("lan-reuse");
        let mut daemon = daemon(&["a"], &temp);
        daemon.config.mode = Mode::Gateway {
            kill_switch: true,
            lan: true,
        };
        daemon.config.lan.interface = Some("no-such-interface".to_owned());
        let previous_lan = raycat_netfilter::Lan {
            interface: "eth0".to_owned(),
            subnets: vec!["10.0.0.0/24".parse().unwrap()],
        };
        daemon.gateway = Some(Rules {
            kill_switch: true,
            lan: Some(previous_lan.clone()),
            ..Rules::default()
        });
        daemon.rules_refusal = Some("замена запрещена тестом");
        let mut next = daemon.config.clone();
        next.mode = Mode::Gateway {
            kill_switch: false,
            lan: true,
        };
        let error = run(daemon.apply_config(&next)).unwrap_err();
        assert!(
            matches!(&error, Refusal::Unavailable(text) if text.contains("запрещена тестом")),
            "правила LAN должны были переиспользоваться без ip: {error:?}"
        );
        let _ = previous_lan;
    }
}
