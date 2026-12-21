//! API демона: HTTP+JSON по unix-сокету. Сокет 0600, соединение принимается только
//! от того же пользователя или root (`SO_PEERCRED`). Состояние читается из `Shared`,
//! которое обновляет демон; изменения (закрепление, обновление) идут ему командами.

use std::collections::HashMap;
use std::convert::Infallible;
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io;
use std::os::unix::fs::{
    DirBuilderExt as _, FileTypeExt as _, MetadataExt as _, OpenOptionsExt as _,
    PermissionsExt as _,
};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, FromRequest, Request, State};
use axum::http::StatusCode;
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use raycat_proto::{
    ErrorBody, Event, Nodes, PinRequest, Pinned, Reloaded, RoutingRules, SettingsPatch,
    SettingsView, SpeedtestProgress, SpeedtestRequest, SpeedtestResult, Status, SubscriptionAdd,
    SubscriptionEdit, SubscriptionRef, UpdateRequest, Updates,
};
use raycat_select::{PinTarget, SpeedSample};
use raycat_xray_api::{OutboundTraffic, XrayApi};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Notify, broadcast, mpsc, oneshot};
use tokio_stream::StreamExt as _;
use tokio_stream::wrappers::BroadcastStream;

use crate::speedtest;
use crate::util::scrub;

/// Сколько обработчик ждёт ответа демона на команду: обновление подписки может идти долго.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(150);
/// Тест скорости: два замера по минуте и ожидание узла в xray.
const SPEEDTEST_TIMEOUT: Duration = Duration::from_secs(300);
const EVENT_BACKLOG: usize = 256;
/// Больше такого тела запроса API не принимает: разбор отказывает до `serde_json`.
const REQUEST_LIMIT: usize = 64 * 1024;

/// Почему демон отказал в команде.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Refusal {
    NotFound(String),
    Invalid(String),
    Unavailable(String),
}

pub(crate) enum Command {
    /// `Some` — закрепить узел «подписка/имя», `None` — снять закрепление.
    Pin {
        node: Option<String>,
        reply: oneshot::Sender<Result<Pinned, Refusal>>,
    },
    Update {
        subscription: Option<String>,
        reply: oneshot::Sender<Result<Updates, Refusal>>,
    },
    /// Тест скорости: демон закрепляет узел, качает и возвращает прежнее закрепление.
    Speedtest {
        request: SpeedtestRequest,
        reply: oneshot::Sender<Result<SpeedtestResult, Refusal>>,
    },
    /// Снимает закрепление теста, возвращает `pin` и сохраняет удачный замер;
    /// `ack` получает ответ, когда это сделано.
    SpeedtestRestore {
        pin: Option<PinTarget>,
        measured: Option<SpeedSample>,
        ack: oneshot::Sender<()>,
    },
    /// Перечитать файл настроек (`POST /v1/reload`).
    Reload {
        reply: oneshot::Sender<Result<Reloaded, Refusal>>,
    },
    /// Изменить настройки в файле и применить (`PATCH /v1/settings`).
    Patch {
        patch: SettingsPatch,
        reply: oneshot::Sender<Result<Reloaded, Refusal>>,
    },
    /// Текущие значения настроек (`GET /v1/settings`).
    Settings {
        reply: oneshot::Sender<Result<SettingsView, Refusal>>,
    },
    AddSubscription {
        request: SubscriptionAdd,
        reply: oneshot::Sender<Result<Reloaded, Refusal>>,
    },
    EditSubscription {
        request: SubscriptionEdit,
        reply: oneshot::Sender<Result<Reloaded, Refusal>>,
    },
    RemoveSubscription {
        request: SubscriptionRef,
        reply: oneshot::Sender<Result<Reloaded, Refusal>>,
    },
    /// Свои правила маршрутизации (`GET /v1/routing`).
    RoutingRules {
        reply: oneshot::Sender<Result<RoutingRules, Refusal>>,
    },
    /// Заменить свои правила маршрутизации (`PUT /v1/routing`).
    SetRoutingRules {
        rules: RoutingRules,
        reply: oneshot::Sender<Result<Reloaded, Refusal>>,
    },
}

/// Общее состояние демона для обработчиков API.
pub(crate) struct Shared {
    started: Instant,
    status: Mutex<Status>,
    nodes: Mutex<Nodes>,
    xray: Mutex<Option<XrayApi>>,
    /// Тег узла, который xray закрепил в балансировщике: по нему тест ждёт применения узла.
    xray_pin: Mutex<Option<String>>,
    /// Ход теста скорости; `None`, когда теста нет.
    speedtest: Mutex<Option<SpeedtestProgress>>,
    /// Прерывание идущего теста для `DELETE /v1/speedtest`.
    speedtest_cancel: Mutex<Option<Arc<Notify>>>,
    events: broadcast::Sender<Event>,
    commands: mpsc::UnboundedSender<Command>,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    pub(crate) fn new(status: Status) -> (Arc<Self>, mpsc::UnboundedReceiver<Command>) {
        let (commands, receiver) = mpsc::unbounded_channel();
        let (events, _) = broadcast::channel(EVENT_BACKLOG);
        let shared = Arc::new(Self {
            started: Instant::now(),
            status: Mutex::new(status),
            nodes: Mutex::new(Nodes {
                selected: None,
                nodes: Vec::new(),
            }),
            xray: Mutex::new(None),
            xray_pin: Mutex::new(None),
            speedtest: Mutex::new(None),
            speedtest_cancel: Mutex::new(None),
            events,
            commands,
        });
        (shared, receiver)
    }

    pub(crate) fn publish_status(&self, status: Status) -> bool {
        let mut slot = locked(&self.status);
        if *slot == status {
            return false;
        }
        *slot = status;
        true
    }

    pub(crate) fn publish_nodes(&self, nodes: Nodes) -> bool {
        let mut slot = locked(&self.nodes);
        if *slot == nodes {
            return false;
        }
        *slot = nodes;
        true
    }

    /// Клиент API xray для запросов трафика; `None`, пока xray не работает.
    pub(crate) fn set_xray(&self, api: Option<XrayApi>) {
        *locked(&self.xray) = api;
    }

    pub(crate) fn set_xray_pin(&self, tag: Option<String>) {
        *locked(&self.xray_pin) = tag;
    }

    pub(crate) fn xray_pin(&self) -> Option<String> {
        locked(&self.xray_pin).clone()
    }

    /// Занимает место теста скорости; `false`, если тест уже идёт.
    pub(crate) fn begin_speedtest(&self, runs: usize) -> bool {
        let mut slot = locked(&self.speedtest);
        if slot.is_some() {
            return false;
        }
        *slot = Some(SpeedtestProgress {
            run: 0,
            runs,
            percent: 0,
        });
        *locked(&self.speedtest_cancel) = Some(Arc::new(Notify::new()));
        true
    }

    /// Прерывание для задачи теста; `None`, когда теста нет.
    pub(crate) fn speedtest_cancel_handle(&self) -> Option<Arc<Notify>> {
        locked(&self.speedtest_cancel).clone()
    }

    /// Прерывает идущий тест; `false`, если теста нет.
    pub(crate) fn cancel_speedtest(&self) -> bool {
        match locked(&self.speedtest_cancel).as_ref() {
            Some(cancel) => {
                cancel.notify_one();
                true
            }
            None => false,
        }
    }

    pub(crate) fn speedtest_step(&self, run: usize, percent: u8) {
        if let Some(progress) = locked(&self.speedtest).as_mut() {
            progress.run = run;
            progress.percent = percent;
        }
    }

    pub(crate) fn end_speedtest(&self) {
        *locked(&self.speedtest) = None;
        *locked(&self.speedtest_cancel) = None;
    }

    pub(crate) fn speedtest_progress(&self) -> Option<SpeedtestProgress> {
        locked(&self.speedtest).clone()
    }

    /// Отправляет команду демону; `false`, если демон уже остановлен.
    pub(crate) fn command(&self, command: Command) -> bool {
        self.commands.send(command).is_ok()
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    /// Рассылает событие подписчикам потока; без подписчиков ничего не делает.
    pub(crate) fn emit(&self, event: Event) {
        let _ = self.events.send(event);
    }
}

struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}

impl From<Refusal> for ApiError {
    fn from(refusal: Refusal) -> Self {
        match refusal {
            Refusal::NotFound(message) => Self::new(StatusCode::NOT_FOUND, message),
            Refusal::Invalid(message) => Self::new(StatusCode::BAD_REQUEST, message),
            Refusal::Unavailable(message) => Self::new(StatusCode::SERVICE_UNAVAILABLE, message),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(ErrorBody {
                error: self.message,
            }),
        )
            .into_response()
    }
}

pub(crate) fn router(shared: Arc<Shared>) -> Router {
    Router::new()
        .route("/v1/status", get(status))
        .route("/v1/nodes", get(nodes))
        .route("/v1/pin", post(pin).delete(unpin))
        .route("/v1/update", post(update))
        .route("/v1/reload", post(reload))
        .route("/v1/settings", get(settings).patch(patch_settings))
        .route(
            "/v1/subscriptions",
            post(add_subscription)
                .patch(edit_subscription)
                .delete(remove_subscription),
        )
        .route("/v1/routing", get(routing_rules).put(set_routing_rules))
        .route(
            "/v1/speedtest",
            post(run_speedtest)
                .get(speedtest_status)
                .delete(cancel_speedtest),
        )
        .route("/v1/events", get(events))
        .fallback(not_found)
        .layer(DefaultBodyLimit::max(REQUEST_LIMIT))
        .with_state(shared)
}

#[allow(clippy::unused_async)]
async fn not_found() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "такого пути в API нет")
}

#[allow(clippy::unused_async)]
async fn status(State(shared): State<Arc<Shared>>) -> Json<Status> {
    let mut status = locked(&shared.status).clone();
    status.uptime_secs = shared.started.elapsed().as_secs();
    Json(status)
}

/// Раскладывает трафик по тегам один раз: линейный поиск на каждый узел давал O(n²).
fn apply_traffic(nodes: &mut [raycat_proto::Node], traffic: &[OutboundTraffic]) {
    let by_tag: HashMap<&str, &OutboundTraffic> = traffic
        .iter()
        .map(|entry| (entry.tag.as_str(), entry))
        .collect();
    for node in nodes {
        if let Some(found) = by_tag.get(node.tag.as_str()) {
            node.uplink_bytes = Some(found.uplink);
            node.downlink_bytes = Some(found.downlink);
        }
    }
}

async fn nodes(State(shared): State<Arc<Shared>>) -> Json<Nodes> {
    let mut nodes = locked(&shared.nodes).clone();
    let api = locked(&shared.xray).clone();
    if let Some(api) = api
        && let Ok(traffic) = api.outbound_traffic().await
    {
        apply_traffic(&mut nodes.nodes, &traffic);
    }
    Json(nodes)
}

fn too_large() -> ApiError {
    ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "тело запроса больше 64 КиБ")
}

/// Тело запроса, ограниченное `DefaultBodyLimit` роутера: лишнее не буферизуется до
/// `2 МиБ`, а сразу отклоняется с тем же JSON-ответом, что и проверка `parse`.
struct ApiBody(Bytes);

impl<S> FromRequest<S> for ApiBody
where
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        let bytes = Bytes::from_request(request, state)
            .await
            .map_err(|rejection| {
                if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
                    too_large()
                } else {
                    ApiError::new(
                        StatusCode::BAD_REQUEST,
                        scrub(&format!("тело запроса не прочитано: {rejection}"), &[]),
                    )
                }
            })?;
        Ok(Self(bytes))
    }
}

fn parse<T: DeserializeOwned>(body: &[u8]) -> Result<T, ApiError> {
    if body.len() > REQUEST_LIMIT {
        return Err(too_large());
    }
    serde_json::from_slice(body).map_err(|error| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            scrub(
                &format!(
                    "тело запроса не разобрано: строка {}, столбец {}",
                    error.line(),
                    error.column()
                ),
                &[],
            ),
        )
    })
}

/// Отправляет команду демону и ждёт ответа.
async fn ask<T: Serialize>(
    shared: &Shared,
    make: impl FnOnce(oneshot::Sender<Result<T, Refusal>>) -> Command,
) -> Result<Json<T>, ApiError> {
    let (reply, answer) = oneshot::channel();
    shared
        .commands
        .send(make(reply))
        .map_err(|_| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "демон останавливается"))?;
    match tokio::time::timeout(COMMAND_TIMEOUT, answer).await {
        Ok(Ok(Ok(value))) => Ok(Json(value)),
        Ok(Ok(Err(refusal))) => Err(refusal.into()),
        Ok(Err(_)) => Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "демон не ответил на команду",
        )),
        Err(_) => Err(ApiError::new(
            StatusCode::GATEWAY_TIMEOUT,
            "демон не ответил на команду вовремя",
        )),
    }
}

async fn pin(State(shared): State<Arc<Shared>>, body: ApiBody) -> Result<Json<Pinned>, ApiError> {
    let request: PinRequest = parse(&body.0)?;
    ask(&shared, |reply| Command::Pin {
        node: Some(request.node),
        reply,
    })
    .await
}

async fn unpin(State(shared): State<Arc<Shared>>) -> Result<Json<Pinned>, ApiError> {
    ask(&shared, |reply| Command::Pin { node: None, reply }).await
}

async fn update(
    State(shared): State<Arc<Shared>>,
    body: ApiBody,
) -> Result<Json<Updates>, ApiError> {
    let body = &body.0;
    if body.len() > REQUEST_LIMIT {
        return Err(too_large());
    }
    let request: UpdateRequest = if body.iter().all(u8::is_ascii_whitespace) {
        UpdateRequest::default()
    } else {
        parse(body)?
    };
    ask(&shared, |reply| Command::Update {
        subscription: request.subscription,
        reply,
    })
    .await
}

async fn run_speedtest(
    State(shared): State<Arc<Shared>>,
    body: ApiBody,
) -> Result<Json<SpeedtestResult>, ApiError> {
    let request: SpeedtestRequest = parse(&body.0)?;
    speedtest::check(&request)
        .map_err(|message| ApiError::new(StatusCode::BAD_REQUEST, message))?;
    if !shared.begin_speedtest(speedtest::runs(request.streams).len()) {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "тест скорости уже идёт",
        ));
    }
    let (reply, answer) = oneshot::channel();
    if !shared.command(Command::Speedtest { request, reply }) {
        shared.end_speedtest();
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "демон останавливается",
        ));
    }
    match tokio::time::timeout(SPEEDTEST_TIMEOUT, answer).await {
        Ok(Ok(Ok(result))) => Ok(Json(result)),
        Ok(Ok(Err(refusal))) => Err(refusal.into()),
        Ok(Err(_)) => Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "демон не ответил на команду",
        )),
        Err(_) => {
            shared.cancel_speedtest();
            Err(ApiError::new(
                StatusCode::GATEWAY_TIMEOUT,
                "тест скорости не уложился в срок",
            ))
        }
    }
}

/// `POST /v1/reload`: перечитать файл настроек. Битый файл — ошибка, демон держит старый конфиг.
async fn reload(State(shared): State<Arc<Shared>>) -> Result<Json<Reloaded>, ApiError> {
    ask(&shared, |reply| Command::Reload { reply }).await
}

/// Частичное изменение через `PATCH /v1/settings`; размер тела ограничен `REQUEST_LIMIT`.
async fn patch_settings(
    State(shared): State<Arc<Shared>>,
    body: ApiBody,
) -> Result<Json<Reloaded>, ApiError> {
    let patch: SettingsPatch = parse(&body.0)?;
    ask(&shared, |reply| Command::Patch { patch, reply }).await
}

/// `GET /v1/settings`: значения, которые можно менять через API, и откуда они взяты.
async fn settings(State(shared): State<Arc<Shared>>) -> Result<Json<SettingsView>, ApiError> {
    ask(&shared, |reply| Command::Settings { reply }).await
}

async fn add_subscription(
    State(shared): State<Arc<Shared>>,
    body: ApiBody,
) -> Result<Json<Reloaded>, ApiError> {
    let request: SubscriptionAdd = parse(&body.0)?;
    ask(&shared, |reply| Command::AddSubscription { request, reply }).await
}

async fn edit_subscription(
    State(shared): State<Arc<Shared>>,
    body: ApiBody,
) -> Result<Json<Reloaded>, ApiError> {
    let request: SubscriptionEdit = parse(&body.0)?;
    ask(&shared, |reply| Command::EditSubscription {
        request,
        reply,
    })
    .await
}

async fn remove_subscription(
    State(shared): State<Arc<Shared>>,
    body: ApiBody,
) -> Result<Json<Reloaded>, ApiError> {
    let request: SubscriptionRef = parse(&body.0)?;
    ask(&shared, |reply| Command::RemoveSubscription {
        request,
        reply,
    })
    .await
}

async fn routing_rules(State(shared): State<Arc<Shared>>) -> Result<Json<RoutingRules>, ApiError> {
    ask(&shared, |reply| Command::RoutingRules { reply }).await
}

async fn set_routing_rules(
    State(shared): State<Arc<Shared>>,
    body: ApiBody,
) -> Result<Json<Reloaded>, ApiError> {
    let rules: RoutingRules = parse(&body.0)?;
    ask(&shared, |reply| Command::SetRoutingRules { rules, reply }).await
}

/// Отмена теста скорости: `true`, если тест шёл и его прерывают; `false` — теста нет.
#[allow(clippy::unused_async)]
async fn cancel_speedtest(State(shared): State<Arc<Shared>>) -> Json<bool> {
    Json(shared.cancel_speedtest())
}

/// Ход теста для окна прогресса в CLI; `null`, когда теста нет.
#[allow(clippy::unused_async)]
async fn speedtest_status(State(shared): State<Arc<Shared>>) -> Json<Option<SpeedtestProgress>> {
    Json(shared.speedtest_progress())
}

fn sse(event: &Event) -> SseEvent {
    SseEvent::default()
        .event(event.name())
        .json_data(event)
        .unwrap_or_else(|_| SseEvent::default().event("error"))
}

#[allow(clippy::unused_async)]
async fn events(
    State(shared): State<Arc<Shared>>,
) -> Sse<impl tokio_stream::Stream<Item = Result<SseEvent, Infallible>>> {
    let receiver = shared.subscribe();
    let hello = Event::Hello {
        version: crate::VERSION.to_owned(),
    };
    let live = BroadcastStream::new(receiver)
        .filter_map(Result::ok)
        .map(|event| Ok::<_, Infallible>(sse(&event)));
    let stream = tokio_stream::once(Ok::<_, Infallible>(sse(&hello))).chain(live);
    Sse::new(stream).keep_alive(KeepAlive::default())
}

/// Файл сокета, созданный этим демоном. При выходе удаляет его, только если по пути
/// всё ещё лежит тот же сокет: новый демон мог уже открыть свой.
pub(crate) struct SocketFile {
    path: PathBuf,
    /// Открытый `O_PATH` дескриптор держит inode занятым, пока guard жив. Без него
    /// ядро может сразу переиспользовать номер inode для сокета нового демона, и
    /// сравнение dev/ino ошибочно признает чужой сокет своим. На некоторых ядрах и
    /// в qemu-user `open(O_PATH)` на Unix-сокете возвращает `ENXIO`; тогда Drop
    /// работает fail-closed и сокет не удаляет (stale-сокет уберёт следующий старт).
    pinned: Option<File>,
    dev: u64,
    ino: u64,
}

impl SocketFile {
    pub(crate) fn new(path: &Path) -> Result<Self> {
        // O_PATH на Unix-сокете поддерживается не везде: qemu-user и некоторые
        // контейнерные ядра отвечают ENXIO. Без удержания inode безопасно сокет не
        // удалить, поэтому такой guard оставляет его до следующего `bind`.
        let pinned = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
            .ok();
        Self::from_pinned(path, pinned)
    }

    /// Создаёт guard с уже открытым (или недоступным) `O_PATH`; вынесено для теста
    /// fallback-ветки, когда ядро не поддерживает `O_PATH` на сокете.
    fn from_pinned(path: &Path, pinned: Option<File>) -> Result<Self> {
        let meta = match &pinned {
            Some(file) => file
                .metadata()
                .with_context(|| format!("не удалось проверить сокет {}", path.display()))?,
            None => fs::symlink_metadata(path)
                .with_context(|| format!("не удалось проверить сокет {}", path.display()))?,
        };
        if !meta.file_type().is_socket() {
            bail!("{} не является сокетом", path.display());
        }
        Ok(Self {
            path: path.to_path_buf(),
            pinned,
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }
}

impl Drop for SocketFile {
    fn drop(&mut self) {
        // Без удержанного O_PATH номер inode мог достаться новому сокету: fail-closed,
        // оставляем файл. Следующий старт демона удалит stale-сокет в `remove_stale`.
        if self.pinned.is_none() {
            return;
        }
        let Ok(meta) = fs::symlink_metadata(&self.path) else {
            return;
        };
        // `pinned` ещё открыт: его inode не мог достаться новому файлу, поэтому
        // совпадение dev/ino действительно означает наш сокет.
        if meta.dev() == self.dev && meta.ino() == self.ino {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Открывает сокет. Старый файл удаляется, только если это сокет, на котором никто
/// не слушает; права 0600.
pub(crate) fn bind(path: &Path) -> Result<UnixListener> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .with_context(|| format!("не удалось создать каталог {}", parent.display()))?;
    }
    remove_stale(path)?;
    let listener = UnixListener::bind(path)
        .with_context(|| format!("не удалось открыть сокет API {}", path.display()))?;
    fs::set_permissions(path, Permissions::from_mode(0o600))
        .with_context(|| format!("не удалось ограничить права сокета {}", path.display()))?;
    Ok(listener)
}

fn remove_stale(path: &Path) -> Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| format!("не удалось проверить {}", path.display()));
        }
    };
    if !meta.file_type().is_socket() {
        bail!(
            "{} уже существует и не является сокетом: удалите его или задайте другой RAYCAT_SOCKET",
            path.display()
        );
    }
    match std::os::unix::net::UnixStream::connect(path) {
        Ok(_) => bail!(
            "на {} уже слушает другой демон raycat: остановите его или задайте другой RAYCAT_SOCKET",
            path.display()
        ),
        Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => fs::remove_file(path)
            .with_context(|| format!("не удалось удалить старый сокет {}", path.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error)
            .with_context(|| format!("не удалось проверить старый сокет {}", path.display())),
    }
}

/// Пускать ли соединение: тот же пользователь, что у демона, или root.
fn uid_allowed(peer: u32, daemon: u32) -> bool {
    peer == daemon || peer == 0
}

struct Guarded {
    listener: UnixListener,
    daemon_uid: u32,
}

impl axum::serve::Listener for Guarded {
    type Io = UnixStream;
    type Addr = tokio::net::unix::SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match self.listener.accept().await {
                Ok((stream, addr)) => {
                    let allowed = stream
                        .peer_cred()
                        .is_ok_and(|cred| uid_allowed(cred.uid(), self.daemon_uid));
                    if allowed {
                        return (stream, addr);
                    }
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.listener.local_addr()
    }
}

/// Обслуживает API, пока задачу не остановят. `daemon_uid` — пользователь демона.
pub(crate) async fn serve(
    listener: UnixListener,
    router: Router,
    daemon_uid: u32,
) -> io::Result<()> {
    axum::serve(
        Guarded {
            listener,
            daemon_uid,
        },
        router.into_make_service(),
    )
    .await
}

#[cfg(test)]
mod tests {
    use raycat_proto::{
        CurrentNode, Mode, Node, NodeStatus, SubscriptionStatus, Tunnel, UpdateResult, XrayState,
        XrayStatus,
    };
    use std::os::unix::net::UnixListener as StdListener;
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

    use super::*;
    use crate::testing::TempDir;

    fn sample_status() -> Status {
        Status {
            version: "0.1.0".to_owned(),
            mode: Mode::Proxy,
            uptime_secs: 0,
            kill_switch: None,
            xray: XrayStatus {
                running: true,
                pid: Some(42),
                restarts: 0,
                api_silent_secs: Some(0),
                api_stuck: false,
            },
            tunnel: Tunnel::Working,
            node: Some(CurrentNode {
                id: "main/NL-1".to_owned(),
                subscription: "main".to_owned(),
                name: "NL-1".to_owned(),
                latency_ms: Some(31),
                pinned: false,
                reason: Some("выбран лучший живой узел «NL-1»".to_owned()),
            }),
            subscriptions: vec![SubscriptionStatus {
                name: "main".to_owned(),
                url: "https://sub.example.com/…1234".to_owned(),
                title: Some("Тест".to_owned()),
                used_bytes: Some(3),
                total_bytes: Some(100),
                expire: Some(0),
                nodes: 1,
                updated_at: Some(1_000),
                next_update: Some(2_000),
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

    fn sample_nodes() -> Nodes {
        Nodes {
            selected: Some("main/NL-1".to_owned()),
            nodes: vec![Node {
                id: "main/NL-1".to_owned(),
                subscription: "main".to_owned(),
                name: "NL-1".to_owned(),
                tag: "node-001-main".to_owned(),
                status: NodeStatus::Alive,
                latency_ms: Some(31),
                speed_bps: Some(95_300_000),
                speed_at: Some(1_790_000_000),
                failures: 0,
                alive_for_secs: Some(60),
                last_error: None,
                selected: true,
                pinned: false,
                protocol: None,
                transport: None,
                security: None,
                checks: Vec::new(),
                uplink_bytes: None,
                downlink_bytes: None,
                excluded: false,
            }],
        }
    }

    fn added_subscription_reply(request: &SubscriptionAdd) -> Result<Reloaded, Refusal> {
        if request.name.is_empty() {
            Err(Refusal::Invalid("имя подписки пустое".to_owned()))
        } else {
            Ok(Reloaded {
                changed: false,
                xray_restart: false,
                restart_required: vec![format!(
                    "subscription.{}: url, app, platform",
                    request.name
                )],
            })
        }
    }

    fn edited_subscription_reply(request: &SubscriptionEdit) -> Result<Reloaded, Refusal> {
        if request.name == "nope" {
            Err(Refusal::NotFound(
                "подписки «nope» нет в настройках".to_owned(),
            ))
        } else {
            Ok(Reloaded {
                changed: false,
                xray_restart: false,
                restart_required: vec![format!("subscription.{}: url", request.name)],
            })
        }
    }

    fn removed_subscription_reply(request: &SubscriptionRef) -> Result<Reloaded, Refusal> {
        if request.name == "main" {
            Err(Refusal::Invalid("нужна хотя бы одна подписка".to_owned()))
        } else {
            Ok(Reloaded {
                changed: false,
                xray_restart: false,
                restart_required: vec!["subscription (состав)".to_owned()],
            })
        }
    }

    fn routing_rules_reply() -> RoutingRules {
        RoutingRules {
            rules: vec![raycat_proto::RoutingRuleSpec {
                action: "direct".to_owned(),
                domains: vec!["example.com".to_owned()],
                ips: Vec::new(),
            }],
        }
    }

    fn set_routing_rules_reply(rules: &RoutingRules) -> Result<Reloaded, Refusal> {
        if rules.rules.is_empty() {
            Err(Refusal::Invalid("нет правил".to_owned()))
        } else {
            Ok(Reloaded {
                changed: true,
                xray_restart: true,
                restart_required: Vec::new(),
            })
        }
    }

    /// Фейковое состояние демона: команды выполняет небольшая задача.
    struct Fixture {
        _temp: TempDir,
        socket: std::path::PathBuf,
        shared: Arc<Shared>,
    }

    fn fixture() -> Fixture {
        let temp = TempDir::new("api");
        let socket = temp.path().join("raycat.sock");
        let (shared, mut commands) = Shared::new(sample_status());
        shared.publish_nodes(sample_nodes());
        let daemon_side = Arc::clone(&shared);
        tokio::spawn(async move {
            while let Some(command) = commands.recv().await {
                match command {
                    Command::Pin { node, reply } => {
                        let answer = if node.as_deref().is_none_or(|name| name == "main/NL-1") {
                            Ok(Pinned { node })
                        } else {
                            Err(Refusal::NotFound(format!(
                                "узла «{}» нет среди узлов подписок",
                                node.unwrap_or_default()
                            )))
                        };
                        let _ = reply.send(answer);
                    }
                    Command::Update {
                        subscription,
                        reply,
                    } => {
                        let answer = match subscription.as_deref() {
                            Some("nope") => Err(Refusal::NotFound(
                                "подписки «nope» нет в настройках".to_owned(),
                            )),
                            _ => Ok(Updates {
                                results: vec![UpdateResult {
                                    subscription: "main".to_owned(),
                                    ok: true,
                                    message: "узлов: 1".to_owned(),
                                    nodes: Some(1),
                                }],
                            }),
                        };
                        let _ = reply.send(answer);
                    }
                    Command::Speedtest { reply, .. } => {
                        daemon_side.end_speedtest();
                        let _ = reply.send(Ok(raycat_proto::SpeedtestResult {
                            node: "main/NL-1".to_owned(),
                            url: "https://speed.example.com/…down".to_owned(),
                            runs: Vec::new(),
                            hint: None,
                        }));
                    }
                    Command::SpeedtestRestore { ack, .. } => {
                        let _ = ack.send(());
                    }
                    Command::Reload { .. } | Command::Patch { .. } | Command::Settings { .. } => {}
                    Command::AddSubscription { request, reply } => {
                        let _ = reply.send(added_subscription_reply(&request));
                    }
                    Command::EditSubscription { request, reply } => {
                        let _ = reply.send(edited_subscription_reply(&request));
                    }
                    Command::RemoveSubscription { request, reply } => {
                        let _ = reply.send(removed_subscription_reply(&request));
                    }
                    Command::RoutingRules { reply } => {
                        let _ = reply.send(Ok(routing_rules_reply()));
                    }
                    Command::SetRoutingRules { rules, reply } => {
                        let _ = reply.send(set_routing_rules_reply(&rules));
                    }
                }
            }
        });
        let listener = bind(&socket).unwrap();
        tokio::spawn(serve(
            listener,
            router(Arc::clone(&shared)),
            crate::paths::euid(),
        ));
        Fixture {
            _temp: temp,
            socket,
            shared,
        }
    }

    async fn request(socket: &Path, method: &str, target: &str, body: &str) -> (u16, String) {
        let head = format!(
            "{method} {target} HTTP/1.1\r\nHost: raycat\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let mut raw = Vec::new();
        let mut last_error = None;
        // Под медленной эмуляцией qemu закрытие сокета после ответа иногда приходит
        // как ECONNRESET: уже прочитанные байты ответа важнее кода закрытия, а пустой
        // сброс до ответа повторяем.
        for _ in 0..2 {
            let mut stream = match UnixStream::connect(socket).await {
                Ok(stream) => stream,
                Err(error) => {
                    last_error = Some(error);
                    continue;
                }
            };
            if let Err(error) = stream.write_all(head.as_bytes()).await {
                last_error = Some(error);
                continue;
            }
            raw.clear();
            match stream.read_to_end(&mut raw).await {
                Ok(_) => break,
                Err(error)
                    if error.kind() == std::io::ErrorKind::ConnectionReset && !raw.is_empty() =>
                {
                    break;
                }
                Err(error) => last_error = Some(error),
            }
            tokio::task::yield_now().await;
        }
        assert!(
            !raw.is_empty(),
            "не удалось получить ответ API: {last_error:?}"
        );
        let text = String::from_utf8(raw).unwrap();
        let (head, body) = text.split_once("\r\n\r\n").unwrap();
        let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
        (status, body.to_owned())
    }

    async fn json(
        socket: &Path,
        method: &str,
        target: &str,
        body: &str,
    ) -> (u16, serde_json::Value) {
        let (status, text) = request(socket, method, target, body).await;
        (status, serde_json::from_str(&text).unwrap())
    }

    #[tokio::test]
    async fn status_reports_the_published_state_and_uptime() {
        let fixture = fixture();
        let (code, body) = json(&fixture.socket, "GET", "/v1/status", "").await;
        assert_eq!(code, 200);
        assert_eq!(body["version"], "0.1.0");
        assert_eq!(body["mode"], "proxy");
        assert_eq!(body["xray"]["pid"], 42);
        assert_eq!(body["node"]["id"], "main/NL-1");
        assert_eq!(
            body["subscriptions"][0]["url"],
            "https://sub.example.com/…1234"
        );
        assert!(body["uptime_secs"].as_u64().is_some());

        let mut changed = sample_status();
        changed.xray.restarts = 3;
        fixture.shared.publish_status(changed);
        let (_, body) = json(&fixture.socket, "GET", "/v1/status", "").await;
        assert_eq!(body["xray"]["restarts"], 3);
    }

    #[tokio::test]
    async fn nodes_come_from_the_snapshot_without_xray_traffic() {
        let fixture = fixture();
        let (code, body) = json(&fixture.socket, "GET", "/v1/nodes", "").await;
        assert_eq!(code, 200);
        assert_eq!(body["selected"], "main/NL-1");
        assert_eq!(body["nodes"][0]["tag"], "node-001-main");
        assert_eq!(body["nodes"][0]["status"], "alive");
        assert!(body["nodes"][0]["uplink_bytes"].is_null());
    }

    #[test]
    fn traffic_is_merged_by_tag_for_every_node() {
        let mut nodes = sample_nodes();
        let mut second = nodes.nodes[0].clone();
        second.id = "main/DE-2".to_owned();
        second.name = "DE-2".to_owned();
        second.tag = "node-002-main".to_owned();
        second.selected = false;
        nodes.nodes.push(second);
        let traffic = vec![
            OutboundTraffic {
                tag: "node-002-main".to_owned(),
                uplink: 7,
                downlink: 11,
            },
            OutboundTraffic {
                tag: "node-001-main".to_owned(),
                uplink: 3,
                downlink: 5,
            },
        ];
        apply_traffic(&mut nodes.nodes, &traffic);
        assert_eq!(
            (nodes.nodes[0].uplink_bytes, nodes.nodes[0].downlink_bytes),
            (Some(3), Some(5))
        );
        assert_eq!(
            (nodes.nodes[1].uplink_bytes, nodes.nodes[1].downlink_bytes),
            (Some(7), Some(11))
        );

        let mut without = sample_nodes();
        apply_traffic(&mut without.nodes, &[]);
        assert!(without.nodes[0].uplink_bytes.is_none());
        assert!(without.nodes[0].downlink_bytes.is_none());
    }

    #[tokio::test]
    async fn pin_and_unpin_go_through_the_daemon() {
        let fixture = fixture();
        let (code, body) = json(
            &fixture.socket,
            "POST",
            "/v1/pin",
            r#"{"node":"main/NL-1"}"#,
        )
        .await;
        assert_eq!(
            (code, &body["node"]),
            (200, &serde_json::json!("main/NL-1"))
        );

        let (code, body) = json(&fixture.socket, "DELETE", "/v1/pin", "").await;
        assert_eq!(code, 200);
        assert!(body["node"].is_null());
    }

    #[tokio::test]
    async fn pin_errors_are_json_in_russian() {
        let fixture = fixture();
        let (code, body) = json(
            &fixture.socket,
            "POST",
            "/v1/pin",
            r#"{"node":"main/NL-9"}"#,
        )
        .await;
        assert_eq!(code, 404);
        assert!(body["error"].as_str().unwrap().contains("нет среди узлов"));

        let (code, body) = json(&fixture.socket, "POST", "/v1/pin", "не json").await;
        assert_eq!(code, 400);
        assert!(body["error"].as_str().unwrap().contains("не разобрано"));

        let (code, body) = json(&fixture.socket, "POST", "/v1/pin", "{}").await;
        assert_eq!(code, 400);
        assert!(body["error"].is_string());
    }

    #[tokio::test]
    async fn parse_errors_hide_links_and_control_characters() {
        let fixture = fixture();
        let body = "{\"https://panel.example.com/sub/SECRET1234\\u001b[31m\":true}";
        let (code, answer) = json(&fixture.socket, "POST", "/v1/pin", body).await;
        assert_eq!(code, 400, "{answer}");
        let error = answer["error"].as_str().unwrap();
        assert!(!error.contains("SECRET1234"), "{error}");
        assert!(!error.contains("https://"), "{error}");
        assert!(!error.chars().any(char::is_control), "{error:?}");
        assert!(error.contains("не разобрано"), "{error}");
    }

    #[tokio::test]
    async fn update_takes_an_optional_subscription() {
        let fixture = fixture();
        for body in ["", "{}", r#"{"subscription":"main"}"#] {
            let (code, answer) = json(&fixture.socket, "POST", "/v1/update", body).await;
            assert_eq!(code, 200, "{body:?}");
            assert_eq!(answer["results"][0]["ok"], true);
            assert_eq!(answer["results"][0]["nodes"], 1);
        }
        let (code, answer) = json(
            &fixture.socket,
            "POST",
            "/v1/update",
            r#"{"subscription":"nope"}"#,
        )
        .await;
        assert_eq!(code, 404);
        assert!(answer["error"].as_str().unwrap().contains("nope"));
    }

    #[tokio::test]
    async fn a_long_whitespace_update_body_is_refused_before_the_whitespace_shortcut() {
        let fixture = fixture();
        let body = " \n\t".repeat(30 * 1024);
        assert!(body.len() > REQUEST_LIMIT);
        let (code, answer) = json(&fixture.socket, "POST", "/v1/update", &body).await;
        assert_eq!(code, 413, "{answer}");
        assert!(
            answer["error"].as_str().unwrap().contains("64 КиБ"),
            "{answer}"
        );

        let short = " ".repeat(1024);
        let (code, answer) = json(&fixture.socket, "POST", "/v1/update", &short).await;
        assert_eq!(code, 200, "{answer}");
        assert_eq!(answer["results"][0]["ok"], true);
    }

    #[tokio::test]
    async fn subscriptions_and_routing_go_through_the_daemon() {
        let fixture = fixture();
        let (code, body) = json(
            &fixture.socket,
            "POST",
            "/v1/subscriptions",
            r#"{"name":"backup","url":"https://b.example.com/sub/x","app":"incy","platform":"android"}"#,
        )
        .await;
        assert_eq!(code, 200);
        assert_eq!(
            body["restart_required"][0],
            "subscription.backup: url, app, platform"
        );
        let (code, body) = json(
            &fixture.socket,
            "POST",
            "/v1/subscriptions",
            r#"{"name":"","url":"https://b.example.com/sub/x","app":"happ","platform":"windows"}"#,
        )
        .await;
        assert_eq!(code, 400);
        assert!(body["error"].as_str().unwrap().contains("имя подписки"));

        let (code, body) = json(
            &fixture.socket,
            "PATCH",
            "/v1/subscriptions",
            r#"{"name":"main","url":"https://new.example.com/sub/y"}"#,
        )
        .await;
        assert_eq!(code, 200);
        assert_eq!(body["restart_required"][0], "subscription.main: url");
        let (code, body) = json(
            &fixture.socket,
            "PATCH",
            "/v1/subscriptions",
            r#"{"name":"nope","app":"happ"}"#,
        )
        .await;
        assert_eq!(code, 404);
        assert!(body["error"].as_str().unwrap().contains("nope"));

        let (code, body) = json(
            &fixture.socket,
            "DELETE",
            "/v1/subscriptions",
            r#"{"name":"main"}"#,
        )
        .await;
        assert_eq!(code, 400);
        assert!(body["error"].as_str().unwrap().contains("хотя бы одна"));
        let (code, body) = json(
            &fixture.socket,
            "DELETE",
            "/v1/subscriptions",
            r#"{"name":"backup"}"#,
        )
        .await;
        assert_eq!(code, 200);
        assert_eq!(body["restart_required"][0], "subscription (состав)");

        let (code, body) = json(&fixture.socket, "GET", "/v1/routing", "").await;
        assert_eq!(code, 200);
        assert_eq!(body["rules"][0]["action"], "direct");
        assert_eq!(body["rules"][0]["domains"][0], "example.com");
        let (code, body) = json(
            &fixture.socket,
            "PUT",
            "/v1/routing",
            r#"{"rules":[{"action":"proxy","domains":["*.example.org"],"ips":["10.0.0.0/8"]}]}"#,
        )
        .await;
        assert_eq!(code, 200);
        assert_eq!(body["changed"], true);
        assert_eq!(body["xray_restart"], true);
        let (code, body) = json(&fixture.socket, "PUT", "/v1/routing", r#"{"rules":[]}"#).await;
        assert_eq!(code, 400);
        assert!(body["error"].as_str().unwrap().contains("нет правил"));
    }

    #[tokio::test]
    async fn unknown_paths_get_a_json_error() {
        let fixture = fixture();
        let (code, body) = json(&fixture.socket, "GET", "/v1/nothing", "").await;
        assert_eq!(code, 404);
        assert!(body["error"].is_string());
    }

    #[test]
    fn publishing_the_same_state_twice_reports_no_change() {
        let (shared, _commands) = Shared::new(sample_status());
        let mut changed = sample_status();
        changed.version.push_str("-next");
        assert!(shared.publish_status(changed.clone()));
        assert!(!shared.publish_status(changed));
        assert!(shared.publish_nodes(sample_nodes()));
        assert!(!shared.publish_nodes(sample_nodes()));
    }

    #[test]
    fn the_socket_guard_removes_only_its_own_socket() {
        use std::os::unix::net::UnixListener;

        let temp = TempDir::new("socket-guard");
        let path = temp.path().join("raycat.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let guard = SocketFile::new(&path).unwrap();
        let pins_inode = guard.pinned.is_some();
        drop(guard);
        if !pins_inode {
            eprintln!("O_PATH на сокете недоступен: проверяю fail-closed поведение");
            assert!(
                path.exists(),
                "без удержания inode сокет удалять нельзя: номер inode мог переиспользоваться"
            );
            drop(listener);
            let _ = fs::remove_file(&path);
            return;
        }
        assert!(!path.exists(), "свой сокет с удержанным inode удаляется");
        drop(listener);

        let first = UnixListener::bind(&path).unwrap();
        let guard = SocketFile::new(&path).unwrap();
        drop(first);
        fs::remove_file(&path).unwrap();
        let second = UnixListener::bind(&path).unwrap();
        drop(guard);
        assert!(path.exists(), "чужой сокет не должен удаляться");
        drop(second);
        let _ = fs::remove_file(&path);
    }

    #[tokio::test]
    async fn the_socket_guard_without_op_path_leaves_a_stale_socket_to_the_next_start() {
        use std::os::unix::net::UnixListener;

        let temp = TempDir::new("socket-guard-fallback");
        let path = temp.path().join("raycat.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let guard = SocketFile::from_pinned(&path, None).unwrap();
        assert!(guard.pinned.is_none(), "проверяется fallback без O_PATH");
        drop(listener);
        drop(guard);
        assert!(
            path.exists(),
            "без удержания inode Drop не удаляет сокет (fail-closed)"
        );

        // Следующий старт демона убирает stale-сокет через remove_stale.
        let replacement = bind(&path).unwrap();
        drop(replacement);
        let _ = fs::remove_file(&path);
    }

    #[tokio::test]
    async fn a_stopped_daemon_answers_with_503() {
        let temp = TempDir::new("api-stopped");
        let socket = temp.path().join("raycat.sock");
        let (shared, commands) = Shared::new(sample_status());
        drop(commands);
        tokio::spawn(serve(
            bind(&socket).unwrap(),
            router(shared),
            crate::paths::euid(),
        ));
        let (code, body) = json(&socket, "DELETE", "/v1/pin", "").await;
        assert_eq!(code, 503);
        assert!(body["error"].as_str().unwrap().contains("останавливается"));
    }

    async fn next_event(lines: &mut tokio::io::Lines<BufReader<UnixStream>>) -> (String, String) {
        let mut name = String::new();
        loop {
            let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
                .await
                .expect("событие не пришло")
                .unwrap()
                .expect("поток закрыт");
            if let Some(value) = line.strip_prefix("event:") {
                name = value.trim().to_owned();
            } else if let Some(data) = line.strip_prefix("data:") {
                return (name, data.trim().to_owned());
            }
        }
    }

    #[tokio::test]
    async fn events_stream_starts_with_hello_and_carries_new_events() {
        let fixture = fixture();
        let mut stream = UnixStream::connect(&fixture.socket).await.unwrap();
        stream
            .write_all(
                b"GET /v1/events HTTP/1.1\r\nHost: raycat\r\nAccept: text/event-stream\r\n\r\n",
            )
            .await
            .unwrap();
        let mut lines = BufReader::new(stream).lines();
        let (name, data) = next_event(&mut lines).await;
        assert_eq!(name, "hello");
        assert!(data.contains("\"type\":\"hello\""));

        fixture.shared.emit(Event::NodeChanged {
            from: Some("main/NL-1".to_owned()),
            to: Some("main/DE-2".to_owned()),
            reason: "быстрее".to_owned(),
        });
        fixture.shared.emit(Event::Xray {
            state: XrayState::Exited,
            message: "упал".to_owned(),
        });
        let (name, data) = next_event(&mut lines).await;
        assert_eq!(name, "node_changed");
        let event: Event = serde_json::from_str(&data).unwrap();
        assert!(
            matches!(event, Event::NodeChanged { ref to, .. } if to.as_deref() == Some("main/DE-2"))
        );
        let (name, _) = next_event(&mut lines).await;
        assert_eq!(name, "xray");
    }

    #[tokio::test]
    async fn the_socket_is_private() {
        let fixture = fixture();
        let mode = fs::metadata(&fixture.socket).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn only_the_daemon_user_and_root_are_let_in() {
        assert!(uid_allowed(1000, 1000));
        assert!(uid_allowed(0, 1000));
        assert!(!uid_allowed(1001, 1000));
        assert!(uid_allowed(0, 0));
    }

    #[tokio::test]
    async fn a_dead_socket_file_is_replaced() {
        let temp = TempDir::new("api-stale");
        let path = temp.path().join("raycat.sock");
        drop(StdListener::bind(&path).unwrap());
        assert!(path.exists());
        let listener = bind(&path).unwrap();
        drop(listener);
    }

    #[tokio::test]
    async fn a_live_socket_is_never_taken_over() {
        let temp = TempDir::new("api-live");
        let path = temp.path().join("raycat.sock");
        let _alive = StdListener::bind(&path).unwrap();
        let error = bind(&path).unwrap_err();
        assert!(error.to_string().contains("уже слушает"), "{error}");
        assert!(UnixStream::connect(&path).await.is_ok());
    }

    #[tokio::test]
    async fn a_regular_file_is_never_deleted() {
        let temp = TempDir::new("api-file");
        let path = temp.path().join("raycat.sock");
        fs::write(&path, "данные").unwrap();
        let error = bind(&path).unwrap_err();
        assert!(error.to_string().contains("не является сокетом"), "{error}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "данные");
    }

    #[tokio::test]
    async fn missing_parent_directories_are_created_private() {
        let temp = TempDir::new("api-parent");
        let path = temp.path().join("run/raycat/raycat.sock");
        let _listener = bind(&path).unwrap();
        let mode = fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[tokio::test]
    async fn speedtest_is_checked_then_answered_by_the_daemon() {
        let fixture = fixture();
        let (code, body) = json(&fixture.socket, "POST", "/v1/speedtest", r#"{"size":500}"#).await;
        assert_eq!(code, 400);
        assert!(body["error"].as_str().unwrap().contains("не меньше 1 МБ"));

        let (code, _) = json(
            &fixture.socket,
            "POST",
            "/v1/speedtest",
            r#"{"size":25000000,"url":"http://example.com/"}"#,
        )
        .await;
        assert_eq!(code, 400);

        let (code, _) = json(
            &fixture.socket,
            "POST",
            "/v1/speedtest",
            r#"{"size":25000000,"streams":9}"#,
        )
        .await;
        assert_eq!(code, 400);

        let (code, body) = json(
            &fixture.socket,
            "POST",
            "/v1/speedtest",
            r#"{"size":25000000,"streams":1}"#,
        )
        .await;
        assert_eq!(code, 200);
        assert_eq!(body["node"], "main/NL-1");
        assert_eq!(body["runs"], serde_json::json!([]));

        let (code, body) = json(&fixture.socket, "GET", "/v1/speedtest", "").await;
        assert_eq!(code, 200);
        assert!(body.is_null());
    }

    #[test]
    fn a_speedtest_is_cancelled_only_while_it_runs() {
        let (shared, _commands) = Shared::new(sample_status());
        assert!(!shared.cancel_speedtest());
        assert!(shared.begin_speedtest(1));
        assert!(shared.cancel_speedtest());
        shared.end_speedtest();
        assert!(!shared.cancel_speedtest());
    }

    #[tokio::test]
    async fn a_settings_body_over_64_kib_is_refused() {
        let fixture = fixture();
        let body = format!(
            "{{\"changes\":[{{\"key\":\"{}\"}}]}}",
            "x".repeat(70 * 1024)
        );
        let (code, text) = json(&fixture.socket, "PATCH", "/v1/settings", &body).await;
        assert_eq!(code, 413, "{text}");
        assert!(text.to_string().contains("64 КиБ"), "{text}");
    }

    #[tokio::test]
    async fn bodies_over_64_kib_are_refused_for_other_endpoints() {
        let fixture = fixture();
        let body = format!("{{\"node\":\"{}\"}}", "x".repeat(70 * 1024));
        let (code, text) = json(&fixture.socket, "POST", "/v1/pin", &body).await;
        assert_eq!(code, 413, "{text}");
        assert!(text.to_string().contains("64 КиБ"), "{text}");
    }

    #[tokio::test]
    async fn unknown_request_fields_are_refused() {
        let fixture = fixture();
        let (code, body) = json(
            &fixture.socket,
            "POST",
            "/v1/pin",
            r#"{"node":"main/NL-1","extra":true}"#,
        )
        .await;
        assert_eq!(code, 400, "{body}");
        assert!(
            body["error"].as_str().unwrap().contains("не разобрано"),
            "{body}"
        );
    }

    #[test]
    fn only_one_speedtest_runs_at_a_time() {
        let (shared, _commands) = Shared::new(sample_status());
        assert!(shared.begin_speedtest(2));
        assert!(!shared.begin_speedtest(1));
        shared.speedtest_step(1, 40);
        let progress = shared.speedtest_progress().unwrap();
        assert_eq!((progress.run, progress.runs, progress.percent), (1, 2, 40));
        shared.end_speedtest();
        assert!(shared.speedtest_progress().is_none());
        assert!(shared.begin_speedtest(1));
    }

    #[test]
    fn the_xray_pin_is_remembered_for_the_speedtest() {
        let (shared, _commands) = Shared::new(sample_status());
        assert_eq!(shared.xray_pin(), None);
        shared.set_xray_pin(Some("node-001-main".to_owned()));
        assert_eq!(shared.xray_pin().as_deref(), Some("node-001-main"));
    }
}
