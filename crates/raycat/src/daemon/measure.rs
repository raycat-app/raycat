//! Тест скорости по запросу. Демон закрепляет узел только в памяти, ждёт, пока xray его
//! применит, качает через служебный вход и в конце возвращает прежнее закрепление, даже если
//! замеры не удались. Временное закрепление на диск не пишется, а удачный замер сохраняется
//! в `speeds.json` и попадает в выбор узла до истечения `selection.speed_ttl`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use raycat_http::{Client, Url, redact};
use raycat_proto::{SpeedtestRequest, SpeedtestResult, SpeedtestRun};
use raycat_select::{PinTarget, SpeedSample};
use raycat_xray::SpeedtestInbound;
use tokio::sync::{Notify, oneshot};
use tokio::task::JoinSet;
use tokio::time::Instant;

use super::{Daemon, stored_pin};
use crate::api::{Command, Refusal, Shared};
use crate::log::{info, warn};
use crate::selection;
use crate::speedtest;
use crate::store::StoredSpeed;
use crate::util::{config_urls, scrub};

/// Сколько ждать, пока xray применит закреплённый узел.
const APPLY_TIMEOUT: Duration = Duration::from_secs(15);
const APPLY_POLL: Duration = Duration::from_millis(100);

type Reply = oneshot::Sender<Result<SpeedtestResult, Refusal>>;

/// Предел одного замера: дольше — замер останавливается, а пришедшее идёт в результат.
const MEASURE_LIMIT: Duration = Duration::from_secs(15);
/// Сколько при отмене ждать, пока blocking-потоки заметят stop и завершатся.
/// Заблокированное чтение сокета всё равно ограничено сроком клиента.
const CANCEL_DRAIN: Duration = Duration::from_secs(1);

/// Узел, через который идёт тест: `id` для ответа и тег в xray.
struct NodeTarget {
    id: String,
    tag: String,
}

/// Всё, что нужно тесту, чтобы идти в отдельной задаче без демона.
struct Job {
    shared: Arc<Shared>,
    inbound: SpeedtestInbound,
    request: SpeedtestRequest,
    /// Адреса замера по порядку: основной и запасные.
    addresses: Vec<speedtest::Address>,
    target: NodeTarget,
    reply: Reply,
    apply_timeout: Duration,
    measure_limit: Duration,
    /// Ссылки настроенных подписок: по ним чистятся идентификаторы в ответе и журнале.
    urls: Vec<String>,
    /// `DELETE /v1/speedtest` будит эту задачу, и замер прерывается.
    cancel: Arc<Notify>,
}

impl Daemon {
    #[cfg(test)]
    pub(super) fn start_speedtest(&mut self, request: SpeedtestRequest, reply: Reply) {
        match self.speedtest_node_raw(request.node.as_deref()) {
            Ok(node) => self.start_speedtest_with_node(request, node, reply),
            Err(refusal) => {
                self.shared.end_speedtest();
                let _ = reply.send(Err(self.scrub_refusal(refusal)));
            }
        }
    }

    pub(super) fn start_speedtest_with_node(
        &mut self,
        request: SpeedtestRequest,
        node: raycat_select::NodeInfo,
        reply: Reply,
    ) {
        let pin = selection::pin_from_id(&node.id).unwrap_or(PinTarget {
            subscription: node.subscription.clone(),
            node: node.name.clone(),
        });
        self.speedtest_previous_selection = self.selector.current_id().map(str::to_owned);
        self.selector.set_pin(Some(pin));
        self.next_select = Instant::now();
        self.speedtest_active = true;
        let addresses = speedtest::addresses(request.url.as_deref());
        let urls = config_urls(&self.config)
            .into_iter()
            .map(str::to_owned)
            .collect();
        let job = Job {
            shared: Arc::clone(&self.shared),
            inbound: self.speedtest.clone(),
            request,
            addresses,
            target: NodeTarget {
                id: node.id,
                tag: node.tag,
            },
            reply,
            apply_timeout: APPLY_TIMEOUT,
            measure_limit: MEASURE_LIMIT,
            urls,
            cancel: self.shared.speedtest_cancel_handle().unwrap_or_default(),
        };
        tokio::spawn(run(job));
    }

    /// Возвращает закрепление из текущих настроек и сохранённого файла, сохраняет
    /// удачный замер и подтверждает это задаче теста. Переданное из задачи `pin` не
    /// используется: за время теста закрепление могли поменять через reload.
    pub(super) fn finish_speedtest(
        &mut self,
        _pin: Option<PinTarget>,
        measured: Option<SpeedSample>,
        ack: oneshot::Sender<()>,
    ) {
        self.speedtest_active = false;
        let pin = stored_pin(&self.store, &self.config);
        if measured.is_none() && pin.is_none() {
            if let Some(previous) = self.speedtest_previous_selection.take() {
                let now = selection::now();
                let present = self
                    .selector
                    .snapshot(now)
                    .nodes
                    .iter()
                    .any(|node| node.id == previous);
                if present
                    && self.selector.current_id() != Some(previous.as_str())
                    && let Some(target) = selection::pin_from_id(&previous)
                {
                    // Возвращаем прежний выбранный узел без ручного закрепления:
                    // следующий шаг выбора не должен оставлять узел теста.
                    self.selector.set_pin(Some(target));
                    let _ = self.selector.step(now, &[]);
                }
            }
        } else {
            self.speedtest_previous_selection = None;
        }
        self.selector.set_pin(pin);
        if let Some(sample) = measured {
            self.record_speed(sample);
        }
        self.next_select = Instant::now();
        let _ = ack.send(());
    }

    /// Запоминает замер в `speeds.json` и в выборе узла. Ошибка записи не отменяет
    /// уже полученный результат теста: она попадает в журнал, а замер живёт в памяти.
    fn record_speed(&mut self, sample: SpeedSample) {
        let stored = StoredSpeed {
            bits_per_sec: sample.bits_per_sec,
            measured_at: sample.measured_at.as_secs(),
        };
        if let Err(error) = self.store.save_speed(&sample.id, stored) {
            let urls = config_urls(&self.config);
            let shown = scrub(&sample.id, &urls);
            let error = scrub(&format!("{error:#}"), &urls);
            warn!("замер скорости «{shown}» не сохранён: {error}");
        }
        self.selector.set_speed(sample);
    }

    #[cfg(test)]
    pub(super) fn speedtest_node(
        &self,
        query: Option<&str>,
    ) -> Result<raycat_select::NodeInfo, Refusal> {
        self.speedtest_node_raw(query)
            .map_err(|refusal| self.scrub_refusal(refusal))
    }

    pub(super) fn speedtest_node_raw(
        &self,
        query: Option<&str>,
    ) -> Result<raycat_select::NodeInfo, Refusal> {
        let snapshot = self.selector.snapshot(selection::now());
        let found = match query {
            Some(id) => snapshot.nodes.into_iter().find(|node| node.id == id),
            None => snapshot.nodes.into_iter().find(|node| node.selected),
        };
        found.ok_or_else(|| match query {
            Some(id) => Refusal::NotFound(format!("узла «{id}» нет среди узлов подписок")),
            None => Refusal::Unavailable(
                "узел не выбран: подписки ещё не дали рабочих узлов".to_owned(),
            ),
        })
    }
}

/// Весь тест: узел, замеры, возврат закрепления и ответ. Закрепление возвращается и после
/// ошибки, поэтому ответ уходит только после того, как демон его вернул.
async fn run(job: Job) {
    let Job {
        shared,
        inbound,
        request,
        addresses,
        target,
        reply,
        apply_timeout,
        measure_limit,
        urls,
        cancel,
    } = job;
    let stop = Arc::new(AtomicBool::new(false));
    let outcome = {
        let measuring = measure(
            &shared,
            &inbound,
            &request,
            &target,
            &addresses,
            apply_timeout,
            measure_limit,
            &stop,
        );
        tokio::pin!(measuring);
        tokio::select! {
            outcome = &mut measuring => outcome,
            () = cancel.notified() => {
                stop.store(true, Ordering::SeqCst);
                // Даём blocking-потокам заметить stop и выйти; ждём ограниченно,
                // чтобы отмена не превращалась в бесконечное ожидание чужого сокета.
                match tokio::time::timeout(CANCEL_DRAIN, &mut measuring).await {
                    Ok(outcome) => outcome,
                    Err(_) => Err(anyhow::anyhow!("тест отменён")),
                }
            }
        }
    };
    let measured = outcome
        .as_ref()
        .ok()
        .and_then(|result| speed_sample(&target, result));
    restore(&shared, measured).await;
    shared.end_speedtest();
    let urls: Vec<&str> = urls.iter().map(String::as_str).collect();
    let answer = match outcome {
        Ok(mut result) => {
            result.node = scrub(&result.node, &urls);
            info!(
                "тест скорости «{}», адрес {}: {}",
                result.node,
                result.url,
                summary(&result.runs)
            );
            Ok(result)
        }
        Err(error) => {
            let message = scrub(&format!("{error:#}"), &urls);
            warn!(
                "тест скорости через «{}» не удался: {message}",
                scrub(&target.id, &urls)
            );
            Err(Refusal::Unavailable(message))
        }
    };
    let _ = reply.send(answer);
}

#[allow(clippy::too_many_arguments)]
async fn measure(
    shared: &Shared,
    inbound: &SpeedtestInbound,
    request: &SpeedtestRequest,
    target: &NodeTarget,
    addresses: &[speedtest::Address],
    apply_timeout: Duration,
    limit: Duration,
    stop: &AtomicBool,
) -> Result<SpeedtestResult> {
    wait_applied(shared, &target.tag, apply_timeout, stop).await?;
    let proxy = Url::parse(&format!("http://127.0.0.1:{}", inbound.port))
        .context("адрес служебного входа xray")?;
    let base = Client {
        proxy: Some(proxy),
        proxy_authorization: Some(speedtest::proxy_authorization(&inbound.credentials)),
        ..Client::default()
    };
    let mut start = 0usize;
    let mut runs = Vec::new();
    let mut used = None;
    for (index, streams) in speedtest::runs(request.streams).into_iter().enumerate() {
        let share = speedtest::share(request.size, streams);
        let (run, position) = measure_run(
            shared,
            &base,
            addresses,
            start,
            index + 1,
            streams,
            share,
            limit,
            stop,
        )
        .await?;
        // Следующий замер сначала пробует тот адрес, с которого пошёл этот, но
        // сохраняет весь список: прежние адреса остаются запасными по кругу.
        start = position;
        used = addresses.get(position).cloned();
        runs.push(run);
    }
    let address = used.context("нет адреса для замера")?;
    let url = redact(&Url::parse(&address.request_url(request.size))?);
    let hint = speedtest::hint(&runs);
    Ok(SpeedtestResult {
        node: target.id.clone(),
        url,
        runs,
        hint,
    })
}

/// Итог одной попытки: замер или сбой адреса, после которого можно взять запасной.
enum Attempt {
    Done(SpeedtestRun),
    Retry(String),
}

/// Один замер: все потоки параллельно. Если адрес подвёл, замер повторяется с запасным,
/// начиная с `start` и далее по кругу, но не дольше `limit`. Возвращает замер и место
/// адреса, с которого он пошёл, в `addresses`.
#[allow(clippy::too_many_arguments)]
async fn measure_run(
    shared: &Shared,
    base: &Client,
    addresses: &[speedtest::Address],
    start: usize,
    index: usize,
    streams: u8,
    share: u64,
    limit: Duration,
    job_stop: &AtomicBool,
) -> Result<(SpeedtestRun, usize)> {
    shared.speedtest_step(index, 0);
    let deadline = Instant::now() + limit;
    let mut reason = "нет адресов для замера".to_owned();
    for offset in 0..addresses.len() {
        let position = (start + offset) % addresses.len();
        let Some(address) = addresses.get(position) else {
            continue;
        };
        if job_stop.load(Ordering::Relaxed) {
            bail!("тест отменён");
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let client = Arc::new(Client {
            total_timeout: remaining,
            ..base.clone()
        });
        match attempt(shared, &client, address, index, streams, share, job_stop).await {
            Ok(Attempt::Done(run)) => {
                // Остановленный пределом времени замер годен, пока к нему что-то пришло.
                if Instant::now() >= deadline && run.bytes < speedtest::MIN_BYTES {
                    bail!("замер дольше {} с, пришло меньше 64 КиБ", limit.as_secs());
                }
                return Ok((run, position));
            }
            Ok(Attempt::Retry(text)) => reason = text,
            Err(error) => return Err(error),
        }
    }
    bail!("{reason}")
}

/// Выставляет stop при любом выходе из `attempt`, включая отмену и досрочную
/// ошибку: blocking-потоки не должны продолжать качать трафик после теста.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Все потоки на одном адресе. Сбой любого потока останавливает остальные;
/// после Fatal/отмены дожидаемся завершения blocking-потоков, чтобы они не
/// остались работать в фоне.
#[allow(clippy::too_many_arguments)]
async fn attempt(
    shared: &Shared,
    client: &Arc<Client>,
    address: &speedtest::Address,
    index: usize,
    streams: u8,
    share: u64,
    job_stop: &AtomicBool,
) -> Result<Attempt> {
    let total = share * u64::from(streams);
    let done = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let _stop_on_drop = StopOnDrop(Arc::clone(&stop));
    let mut set = JoinSet::new();
    for _ in 0..streams {
        let url = Url::parse(&address.request_url(share))?;
        let client = Arc::clone(client);
        let done = Arc::clone(&done);
        let stop = Arc::clone(&stop);
        let _ = set.spawn_blocking(move || speedtest::fetch(&client, &url, share, &done, &stop));
    }
    let mut samples = Vec::new();
    let mut failure = None;
    let mut fatal = None;
    let mut tick = tokio::time::interval(speedtest::PROGRESS_STEP);
    loop {
        tokio::select! {
            joined = set.join_next() => match joined {
                Some(joined) => match joined {
                    Ok(Ok(sample)) => {
                        if fatal.is_none() {
                            samples.push(sample);
                        }
                    }
                    Ok(Err(speedtest::Failure::Retry(text))) => {
                        if fatal.is_none() {
                            stop.store(true, Ordering::SeqCst);
                            failure.get_or_insert(text);
                        }
                    }
                    Ok(Err(speedtest::Failure::Fatal(text))) => {
                        stop.store(true, Ordering::SeqCst);
                        fatal.get_or_insert(text);
                    }
                    Err(error) => {
                        stop.store(true, Ordering::SeqCst);
                        fatal.get_or_insert_with(|| format!("поток замера прервался: {error}"));
                    }
                },
                None => break,
            },
            _ = tick.tick() => {
                if job_stop.load(Ordering::SeqCst) {
                    stop.store(true, Ordering::SeqCst);
                }
                shared.speedtest_step(index, speedtest::percent(done.load(Ordering::Relaxed), total));
            }
        }
    }
    if let Some(text) = fatal {
        bail!("{text}");
    }
    if job_stop.load(Ordering::SeqCst) {
        bail!("тест отменён");
    }
    if let Some(text) = failure {
        return Ok(Attempt::Retry(text));
    }
    // Короткий ответ или обрыв с частью тела не даёт полноценного замера: встроенный
    // адрес уступает запасному, а свой без MIN_BYTES считается сбоем.
    let incomplete = samples
        .iter()
        .any(|sample| sample.short || sample.bytes < share);
    if address.builtin && incomplete {
        return Ok(Attempt::Retry("файл короче замера".to_owned()));
    }
    let run = speedtest::summarize(streams, &samples);
    if incomplete && run.bytes < speedtest::MIN_BYTES {
        return Ok(Attempt::Retry(format!(
            "замер короче {} КиБ",
            speedtest::MIN_BYTES / 1024
        )));
    }
    Ok(Attempt::Done(run))
}

/// Ждёт, пока xray применит узел: иначе замер пошёл бы через прежний узел.
async fn wait_applied(
    shared: &Shared,
    tag: &str,
    timeout: Duration,
    stop: &AtomicBool,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    while shared.xray_pin().as_deref() != Some(tag) {
        if stop.load(Ordering::SeqCst) {
            bail!("тест отменён");
        }
        if Instant::now() >= deadline {
            bail!(
                "xray не применил узел за {} с: см. raycat status",
                timeout.as_secs()
            );
        }
        tokio::time::sleep(APPLY_POLL).await;
    }
    Ok(())
}

/// Лучший замер теста как образец для выбора узла: самая высокая скорость среди потоков.
fn speed_sample(target: &NodeTarget, result: &SpeedtestResult) -> Option<SpeedSample> {
    let mbps = result
        .runs
        .iter()
        .map(|run| run.mbps)
        .filter(|mbps| mbps.is_finite() && *mbps > 0.0)
        .fold(0.0_f64, f64::max);
    let bits_per_sec = mbps_to_bps(mbps)?;
    Some(SpeedSample {
        id: target.id.clone(),
        bits_per_sec,
        measured_at: selection::now(),
    })
}

fn mbps_to_bps(mbps: f64) -> Option<u64> {
    if !mbps.is_finite() || mbps <= 0.0 {
        return None;
    }
    let bits = (mbps * 1_000_000.0).round();
    if !bits.is_finite() || bits < 1.0 {
        return None;
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let bits_per_sec = bits as u64;
    (bits_per_sec > 0).then_some(bits_per_sec)
}

/// Отправляет демону команду вернуть закрепление и сохранить замер, ждёт подтверждения.
/// Само закрепление демон берёт из текущих настроек и сохранённого файла.
async fn restore(shared: &Shared, measured: Option<SpeedSample>) {
    let (ack, acked) = oneshot::channel();
    if shared.command(Command::SpeedtestRestore {
        pin: None,
        measured,
        ack,
    }) {
        let _ = acked.await;
    }
}

fn summary(runs: &[SpeedtestRun]) -> String {
    runs.iter()
        .map(|run| {
            format!(
                "{}: {:.1} Мбит/с, первый байт через {} мс",
                streams_text(run.streams),
                run.mbps,
                run.ttfb_ms
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn streams_text(streams: u8) -> String {
    let word = match streams {
        1 => "поток",
        2..=4 => "потока",
        _ => "потоков",
    };
    format!("{streams} {word}")
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::net::{TcpListener, TcpStream};
    use std::thread;

    use raycat_proto::{Mode, XrayStatus};

    use super::*;

    fn status() -> raycat_proto::Status {
        raycat_proto::Status {
            version: "0.1.0".to_owned(),
            mode: Mode::Proxy,
            uptime_secs: 0,
            kill_switch: None,
            xray: XrayStatus {
                running: true,
                pid: Some(1),
                restarts: 0,
                api_silent_secs: Some(0),
                api_stuck: false,
            },
            tunnel: raycat_proto::Tunnel::Working,
            node: None,
            subscriptions: Vec::new(),
        }
    }

    fn target() -> NodeTarget {
        NodeTarget {
            id: "main/NL-1".to_owned(),
            tag: "node-001-main".to_owned(),
        }
    }

    fn request(streams: Option<u8>, url: Option<&str>) -> SpeedtestRequest {
        SpeedtestRequest {
            node: None,
            size: 4,
            streams,
            url: url.map(str::to_owned),
        }
    }

    fn custom(url: &str) -> speedtest::Address {
        speedtest::Address {
            url: url.to_owned(),
            sized: false,
            builtin: false,
        }
    }

    fn fallback(url: &str) -> speedtest::Address {
        speedtest::Address {
            url: url.to_owned(),
            sized: false,
            builtin: true,
        }
    }

    /// Что отдать на запрос по пути внутри туннеля.
    #[derive(Clone, Copy)]
    enum Served {
        /// Ответ 200 с телом.
        Body(&'static str),
        /// Ответ с указанной строкой статуса и пустым телом.
        Status(&'static str),
        /// Ответ 200 обещает большое тело, отдаёт столько байт и молчит.
        Stall(usize),
    }

    /// Читает заголовки запроса и возвращает их текст.
    fn read_head(sock: &mut TcpStream) -> String {
        let mut raw = Vec::new();
        let mut byte = [0u8; 1];
        while !raw.ends_with(b"\r\n\r\n") {
            if sock.read(&mut byte).unwrap_or(0) == 0 {
                break;
            }
            raw.push(byte[0]);
        }
        String::from_utf8_lossy(&raw).into_owned()
    }

    /// Прокси с туннелем CONNECT: внутри туннеля ответ выбирается по концу пути запроса.
    fn fake_proxy(routes: &'static [(&'static str, Served)]) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            while let Ok((mut sock, _)) = listener.accept() {
                read_head(&mut sock);
                let _ = sock.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n");
                let head = read_head(&mut sock);
                let path = head.split_whitespace().nth(1).unwrap_or_default();
                let served = routes
                    .iter()
                    .find(|(route, _)| path.ends_with(*route))
                    .map_or(Served::Status("404 Not Found"), |(_, served)| *served);
                match served {
                    Served::Body(body) => {
                        let head =
                            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
                        let _ = sock.write_all(head.as_bytes());
                        let _ = sock.write_all(body.as_bytes());
                    }
                    Served::Status(status) => {
                        let head = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n");
                        let _ = sock.write_all(head.as_bytes());
                    }
                    Served::Stall(sent) => {
                        let _ =
                            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n\r\n");
                        let _ = sock.write_all(&vec![b'x'; sent]);
                        thread::sleep(Duration::from_secs(3));
                    }
                }
            }
        });
        port
    }

    #[tokio::test]
    async fn a_failed_test_still_gives_the_pin_back() {
        let (shared, mut commands) = Shared::new(status());
        assert!(shared.begin_speedtest(1));
        let (reply, answer) = oneshot::channel();
        tokio::spawn(run(Job {
            shared: Arc::clone(&shared),
            inbound: SpeedtestInbound {
                port: 9,
                ..speedtest::test_inbound()
            },
            request: request(Some(1), None),
            addresses: speedtest::addresses(None),
            target: target(),
            reply,
            urls: Vec::new(),
            apply_timeout: Duration::from_millis(50),
            measure_limit: MEASURE_LIMIT,
            cancel: Arc::new(Notify::new()),
        }));
        let Some(Command::SpeedtestRestore { ack, .. }) = commands.recv().await else {
            panic!("закрепление не возвращено");
        };
        let _ = ack.send(());
        let refusal = answer.await.unwrap().unwrap_err();
        assert!(
            matches!(refusal, Refusal::Unavailable(ref text) if text.contains("xray не применил")),
            "{refusal:?}"
        );
        assert!(shared.speedtest_progress().is_none());
    }

    #[tokio::test]
    async fn a_test_measures_through_the_proxy_and_gives_the_pin_back() {
        let (shared, mut commands) = Shared::new(status());
        shared.set_xray_pin(Some("node-001-main".to_owned()));
        assert!(shared.begin_speedtest(1));
        let (reply, answer) = oneshot::channel();
        tokio::spawn(run(Job {
            shared: Arc::clone(&shared),
            inbound: SpeedtestInbound {
                port: fake_proxy(&[("/file", Served::Body("0123456789"))]),
                ..speedtest::test_inbound()
            },
            request: request(Some(1), Some("http://203.0.113.7:8080/file")),
            addresses: speedtest::addresses(Some("http://203.0.113.7:8080/file")),
            target: target(),
            reply,
            urls: Vec::new(),
            apply_timeout: Duration::from_secs(5),
            measure_limit: MEASURE_LIMIT,
            cancel: Arc::new(Notify::new()),
        }));
        let Some(Command::SpeedtestRestore { ack, .. }) = commands.recv().await else {
            panic!("закрепление не возвращено");
        };
        let _ = ack.send(());
        let result = answer.await.unwrap().unwrap();
        assert_eq!(result.node, "main/NL-1");
        assert_eq!(result.runs.len(), 1);
        assert_eq!(result.runs[0].bytes, 4);
        assert!(result.hint.is_none());
        assert!(shared.speedtest_progress().is_none());
    }

    #[tokio::test]
    async fn a_speedtest_result_hides_the_node_token_but_keeps_the_raw_sample_id() {
        let (shared, mut commands) = Shared::new(status());
        shared.set_xray_pin(Some("node-001-main".to_owned()));
        assert!(shared.begin_speedtest(1));
        let port = fake_proxy(&[("/slow", Served::Stall(128 * 1024))]);
        let (reply, answer) = oneshot::channel();
        let config_url = "https://a.example.com/sub/token1234";
        tokio::spawn(run(Job {
            shared: Arc::clone(&shared),
            inbound: SpeedtestInbound {
                port,
                ..speedtest::test_inbound()
            },
            request: SpeedtestRequest {
                node: None,
                size: 1_000_000,
                streams: Some(1),
                url: None,
            },
            addresses: vec![custom("http://203.0.113.7:8080/slow")],
            target: NodeTarget {
                id: "main/Node token1234".to_owned(),
                tag: "node-001-main".to_owned(),
            },
            reply,
            apply_timeout: Duration::from_secs(5),
            measure_limit: Duration::from_secs(1),
            urls: vec![config_url.to_owned()],
            cancel: Arc::new(Notify::new()),
        }));
        let Some(Command::SpeedtestRestore { measured, ack, .. }) = commands.recv().await else {
            panic!("закрепление не возвращено");
        };
        assert_eq!(measured.unwrap().id, "main/Node token1234");
        let _ = ack.send(());
        let result = answer.await.unwrap().unwrap();
        assert_eq!(result.node, "main/Node …1234");
        assert!(!result.node.contains("token1234"));
        assert!(shared.speedtest_progress().is_none());
    }

    #[tokio::test]
    async fn a_failed_speedtest_hides_the_node_token_in_the_refusal() {
        let (shared, mut commands) = Shared::new(status());
        shared.set_xray_pin(Some("node-001-main".to_owned()));
        assert!(shared.begin_speedtest(1));
        let port = fake_proxy(&[("/bad", Served::Status("404 token1234"))]);
        let (reply, answer) = oneshot::channel();
        let config_url = "https://a.example.com/sub/token1234";
        tokio::spawn(run(Job {
            shared: Arc::clone(&shared),
            inbound: SpeedtestInbound {
                port,
                ..speedtest::test_inbound()
            },
            request: SpeedtestRequest {
                node: None,
                size: 1_000_000,
                streams: Some(1),
                url: None,
            },
            addresses: vec![custom("http://203.0.113.7:8080/bad")],
            target: NodeTarget {
                id: "main/Node token1234".to_owned(),
                tag: "node-001-main".to_owned(),
            },
            reply,
            apply_timeout: Duration::from_secs(5),
            measure_limit: MEASURE_LIMIT,
            urls: vec![config_url.to_owned()],
            cancel: Arc::new(Notify::new()),
        }));
        let Some(Command::SpeedtestRestore { ack, .. }) = commands.recv().await else {
            panic!("закрепление не возвращено");
        };
        let _ = ack.send(());
        let refusal = answer.await.unwrap().unwrap_err();
        let Refusal::Unavailable(text) = refusal else {
            panic!("ожидался отказ Unavailable");
        };
        assert!(!text.contains("token1234"), "{text}");
        assert!(text.contains("…1234"), "{text}");
        assert!(shared.speedtest_progress().is_none());
    }

    #[tokio::test]
    async fn a_limited_address_moves_the_test_to_the_next_one() {
        let (shared, mut commands) = Shared::new(status());
        shared.set_xray_pin(Some("node-001-main".to_owned()));
        assert!(shared.begin_speedtest(1));
        let port = fake_proxy(&[
            ("/busy", Served::Status("429 Too Many Requests")),
            ("/free", Served::Body("0123456789")),
        ]);
        let (reply, answer) = oneshot::channel();
        tokio::spawn(run(Job {
            shared: Arc::clone(&shared),
            inbound: SpeedtestInbound {
                port,
                ..speedtest::test_inbound()
            },
            request: request(Some(1), None),
            addresses: vec![
                fallback("http://203.0.113.7:8080/busy"),
                fallback("http://203.0.113.7:8080/free"),
            ],
            target: target(),
            reply,
            urls: Vec::new(),
            apply_timeout: Duration::from_secs(5),
            measure_limit: MEASURE_LIMIT,
            cancel: Arc::new(Notify::new()),
        }));
        let Some(Command::SpeedtestRestore { ack, .. }) = commands.recv().await else {
            panic!("закрепление не возвращено");
        };
        let _ = ack.send(());
        let result = answer.await.unwrap().unwrap();
        assert_eq!(result.runs[0].bytes, 4);
        assert!(result.url.ends_with("…free"), "{}", result.url);
    }

    #[tokio::test]
    async fn a_fallback_measure_keeps_the_full_list_and_wraps_from_its_start() {
        let (shared, _commands) = Shared::new(status());
        shared.set_xray_pin(Some("node-001-main".to_owned()));
        assert!(shared.begin_speedtest(1));
        let port = fake_proxy(&[
            ("/first", Served::Body("0123456789")),
            ("/second", Served::Status("429 Too Many Requests")),
        ]);
        let proxy = Url::parse(&format!("http://127.0.0.1:{port}")).unwrap();
        let base = Client {
            proxy: Some(proxy),
            total_timeout: Duration::from_secs(5),
            io_timeout: Duration::from_secs(5),
            ..Client::default()
        };
        let addresses = vec![
            fallback("http://203.0.113.7:8080/first"),
            fallback("http://203.0.113.7:8080/second"),
        ];
        let stop = AtomicBool::new(false);
        let (run, position) =
            measure_run(&shared, &base, &addresses, 1, 1, 1, 4, MEASURE_LIMIT, &stop)
                .await
                .unwrap();
        assert_eq!(position, 0, "после отказа второго адрес вернулся к первому");
        assert_eq!(run.bytes, 4);
        shared.end_speedtest();
    }

    #[tokio::test]
    async fn a_custom_short_answer_below_min_bytes_is_an_error() {
        let (shared, mut commands) = Shared::new(status());
        shared.set_xray_pin(Some("node-001-main".to_owned()));
        assert!(shared.begin_speedtest(1));
        let port = fake_proxy(&[("/short", Served::Body("0123456789"))]);
        let (reply, answer) = oneshot::channel();
        tokio::spawn(run(Job {
            shared: Arc::clone(&shared),
            inbound: SpeedtestInbound {
                port,
                ..speedtest::test_inbound()
            },
            request: SpeedtestRequest {
                node: None,
                size: 1_000_000,
                streams: Some(1),
                url: None,
            },
            addresses: vec![custom("http://203.0.113.7:8080/short")],
            target: target(),
            reply,
            urls: Vec::new(),
            apply_timeout: Duration::from_secs(5),
            measure_limit: MEASURE_LIMIT,
            cancel: Arc::new(Notify::new()),
        }));
        let Some(Command::SpeedtestRestore { ack, .. }) = commands.recv().await else {
            panic!("закрепление не возвращено");
        };
        let _ = ack.send(());
        let refusal = answer.await.unwrap().unwrap_err();
        assert!(
            matches!(refusal, Refusal::Unavailable(ref text) if text.contains("короче")),
            "{refusal:?}"
        );
    }

    #[tokio::test]
    async fn a_slow_server_gives_the_bytes_it_sent_instead_of_an_error() {
        let (shared, mut commands) = Shared::new(status());
        shared.set_xray_pin(Some("node-001-main".to_owned()));
        assert!(shared.begin_speedtest(1));
        let port = fake_proxy(&[("/slow", Served::Stall(128 * 1024))]);
        let (reply, answer) = oneshot::channel();
        tokio::spawn(run(Job {
            shared: Arc::clone(&shared),
            inbound: SpeedtestInbound {
                port,
                ..speedtest::test_inbound()
            },
            request: SpeedtestRequest {
                node: None,
                size: 1_000_000,
                streams: Some(1),
                url: None,
            },
            addresses: vec![custom("http://203.0.113.7:8080/slow")],
            target: target(),
            reply,
            urls: Vec::new(),
            apply_timeout: Duration::from_secs(5),
            measure_limit: Duration::from_secs(1),
            cancel: Arc::new(Notify::new()),
        }));
        let Some(Command::SpeedtestRestore { ack, .. }) = commands.recv().await else {
            panic!("закрепление не возвращено");
        };
        let _ = ack.send(());
        let result = answer.await.unwrap().unwrap();
        let bytes = result.runs[0].bytes;
        assert!((64 * 1024..1_000_000).contains(&bytes), "{bytes}");
        assert!(result.runs[0].seconds > 0.0);
    }

    #[tokio::test]
    async fn a_slow_test_with_almost_no_data_is_an_error() {
        let (shared, mut commands) = Shared::new(status());
        shared.set_xray_pin(Some("node-001-main".to_owned()));
        assert!(shared.begin_speedtest(1));
        let port = fake_proxy(&[("/silent", Served::Stall(1000))]);
        let (reply, answer) = oneshot::channel();
        tokio::spawn(run(Job {
            shared: Arc::clone(&shared),
            inbound: SpeedtestInbound {
                port,
                ..speedtest::test_inbound()
            },
            request: SpeedtestRequest {
                node: None,
                size: 1_000_000,
                streams: Some(1),
                url: None,
            },
            addresses: vec![custom("http://203.0.113.7:8080/silent")],
            target: target(),
            reply,
            urls: Vec::new(),
            apply_timeout: Duration::from_secs(5),
            measure_limit: Duration::from_millis(300),
            cancel: Arc::new(Notify::new()),
        }));
        let Some(Command::SpeedtestRestore { ack, .. }) = commands.recv().await else {
            panic!("закрепление не возвращено");
        };
        let _ = ack.send(());
        let refusal = answer.await.unwrap().unwrap_err();
        assert!(matches!(refusal, Refusal::Unavailable(_)), "{refusal:?}");
    }

    #[tokio::test]
    async fn cancelling_a_test_gives_the_pin_back_at_once() {
        let (shared, mut commands) = Shared::new(status());
        assert!(shared.begin_speedtest(1));
        let (reply, answer) = oneshot::channel();
        tokio::spawn(run(Job {
            shared: Arc::clone(&shared),
            inbound: speedtest::test_inbound(),
            request: request(Some(1), None),
            addresses: speedtest::addresses(None),
            target: target(),
            reply,
            urls: Vec::new(),
            apply_timeout: Duration::from_secs(60),
            measure_limit: MEASURE_LIMIT,
            cancel: shared.speedtest_cancel_handle().unwrap_or_default(),
        }));
        assert!(shared.cancel_speedtest());
        let Some(Command::SpeedtestRestore { ack, .. }) = commands.recv().await else {
            panic!("закрепление не возвращено");
        };
        let _ = ack.send(());
        let refusal = answer.await.unwrap().unwrap_err();
        assert!(
            matches!(refusal, Refusal::Unavailable(ref text) if text.contains("отменён")),
            "{refusal:?}"
        );
        assert!(shared.speedtest_progress().is_none());
        assert!(!shared.cancel_speedtest());
    }

    #[test]
    fn the_word_for_streams_follows_the_count() {
        assert_eq!(streams_text(1), "1 поток");
        assert_eq!(streams_text(3), "3 потока");
        assert_eq!(streams_text(8), "8 потоков");
    }
    #[test]
    fn the_stop_guard_sets_stop_on_drop() {
        let stop = Arc::new(AtomicBool::new(false));
        {
            let _guard = StopOnDrop(Arc::clone(&stop));
            assert!(!stop.load(Ordering::SeqCst));
        }
        assert!(stop.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_fatal_stream_sets_stop_and_drains_the_other_streams() {
        let (shared, _commands) = Shared::new(status());
        assert!(shared.begin_speedtest(1));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let mut first = true;
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().unwrap();
                read_head(&mut sock);
                let _ = sock.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n");
                let _ = read_head(&mut sock);
                if first {
                    first = false;
                    let _ =
                        sock.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n");
                } else {
                    // Второй поток ждёт, пока Fatal первого выставит stop, и только
                    // потом присылает данные — fetch должен их отвергнуть.
                    thread::sleep(Duration::from_millis(100));
                    let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n\r\n");
                    let _ = sock.write_all(&vec![b'x'; 128 * 1024]);
                }
            }
        });
        let proxy = Url::parse(&format!("http://127.0.0.1:{port}")).unwrap();
        let client = Arc::new(Client {
            proxy: Some(proxy),
            total_timeout: Duration::from_secs(5),
            io_timeout: Duration::from_secs(5),
            ..Client::default()
        });
        let job_stop = AtomicBool::new(false);
        let started = Instant::now();
        let result = attempt(
            &shared,
            &client,
            &custom("http://203.0.113.7:8080/file"),
            1,
            2,
            1_000_000,
            &job_stop,
        )
        .await;
        let error = match result {
            Err(error) => error.to_string(),
            Ok(_) => panic!("ожидалась Fatal-ошибка"),
        };
        assert!(error.contains("400"), "{error}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
        server.join().unwrap();
        shared.end_speedtest();
    }
    #[tokio::test]
    async fn cancelling_a_running_measure_stops_streams_and_restores_the_pin() {
        let (shared, mut commands) = Shared::new(status());
        shared.set_xray_pin(Some("node-001-main".to_owned()));
        assert!(shared.begin_speedtest(1));
        let port = fake_proxy(&[("/stall", Served::Stall(1000))]);
        let (reply, answer) = oneshot::channel();
        tokio::spawn(run(Job {
            shared: Arc::clone(&shared),
            inbound: SpeedtestInbound {
                port,
                ..speedtest::test_inbound()
            },
            request: SpeedtestRequest {
                node: None,
                size: 1_000_000,
                streams: Some(1),
                url: Some("http://203.0.113.7:8080/stall".to_owned()),
            },
            addresses: vec![custom("http://203.0.113.7:8080/stall")],
            target: target(),
            reply,
            urls: Vec::new(),
            apply_timeout: Duration::from_secs(5),
            measure_limit: Duration::from_secs(5),
            cancel: shared.speedtest_cancel_handle().unwrap_or_default(),
        }));
        tokio::time::sleep(Duration::from_millis(150)).await;
        let started = Instant::now();
        assert!(shared.cancel_speedtest());
        let Some(Command::SpeedtestRestore { ack, .. }) = commands.recv().await else {
            panic!("закрепление не возвращено");
        };
        let _ = ack.send(());
        let refusal = answer.await.unwrap().unwrap_err();
        assert!(
            matches!(refusal, Refusal::Unavailable(ref text) if text.contains("отменён")),
            "{refusal:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "отмена ждала слишком долго: {:?}",
            started.elapsed()
        );
        assert!(shared.speedtest_progress().is_none());
    }
}
