//! Команды API, выбор узла и состояние для API: часть `Daemon`, которой нужны
//! поля родительского модуля.

use std::collections::HashMap;
use std::time::Duration;

use raycat_config::Mode;
use raycat_proto::{
    CurrentNode, Event, Mode as ApiMode, Node as ApiNode, NodeStatus, Nodes, Pinned, Status,
    SubscriptionStatus, Tunnel, UpdateResult, Updates, XrayStatus,
};
use raycat_select::{Decision, Health, Reason, Snapshot, Status as SelectStatus};
use raycat_subscription::Usage;
use raycat_xray_api::{ApiError, XrayApi};
use tokio::time::Instant;

use super::details;
use super::{Daemon, PendingUpdate, Restart, Sub};
use crate::api::{Command, Refusal};
use crate::log::{self, Level, info, warn};
use crate::util::{config_urls, format_date, local_zone, now_unix, scrub};
use crate::{plan, schedule, selection};

const API_TIMEOUT: Duration = Duration::from_secs(3);
/// Первые секунды после запуска API xray ещё может не отвечать: это не предупреждение.
const API_GRACE: Duration = Duration::from_secs(10);
/// Первый выбор узла после запуска xray: не ждём `check_interval`, чтобы трафик не шёл
/// через узел по умолчанию.
pub(super) const FIRST_SELECT_DELAY: Duration = Duration::from_secs(1);

/// Чистит текст отказа перед отправкой в API: ссылки и секретные части настроенных
/// подписок не должны возвращаться клиенту даже в сообщении об ошибке.
fn scrub_refusal(refusal: Refusal, urls: &[&str]) -> Refusal {
    match refusal {
        Refusal::NotFound(text) => Refusal::NotFound(scrub(&text, urls)),
        Refusal::Invalid(text) => Refusal::Invalid(scrub(&text, urls)),
        Refusal::Unavailable(text) => Refusal::Unavailable(scrub(&text, urls)),
    }
}

/// Ключ узла «подписка/имя»: имя уже вычищено при загрузке подписки, поэтому здесь
/// чистится только подписка — повторная чистка имени исказила бы короткие секреты.
fn shown_id(id: &str, urls: &[&str]) -> String {
    match id.split_once('/') {
        Some((subscription, rest)) => format!("{}/{}", scrub(subscription, urls), rest),
        None => scrub(id, urls),
    }
}

/// Причина выбора: имена узлов уже безопасны после загрузки подписки, чистим только
/// название подписки, иначе повторная чистка может удвоить маску короткого секрета.
fn scrub_reason(reason: &Reason, urls: &[&str]) -> String {
    match reason {
        Reason::ReturnedToSubscription {
            subscription,
            from,
            to,
        } => Reason::ReturnedToSubscription {
            subscription: scrub(subscription, urls),
            from: from.clone(),
            to: to.clone(),
        }
        .to_string(),
        other => other.to_string(),
    }
}

impl Daemon {
    pub(super) async fn command(&mut self, command: Command) {
        match command {
            Command::Pin { node, reply } => {
                let result = self.set_pin_raw(node.as_deref());
                let _ = reply.send(self.scrub_result(result));
            }
            Command::Update {
                subscription,
                reply,
            } => match self.start_update_raw(subscription.as_deref()) {
                Ok(waiting) => self.pending_updates.push(PendingUpdate {
                    waiting,
                    results: Vec::new(),
                    reply,
                }),
                Err(refusal) => {
                    let _ = reply.send(Err(self.scrub_refusal(refusal)));
                }
            },
            Command::Speedtest { request, reply } => {
                match self.speedtest_node_raw(request.node.as_deref()) {
                    Ok(node) => self.start_speedtest_with_node(request, node, reply),
                    Err(refusal) => {
                        self.shared.end_speedtest();
                        let _ = reply.send(Err(self.scrub_refusal(refusal)));
                    }
                }
            }
            Command::SpeedtestRestore { pin, measured, ack } => {
                self.finish_speedtest(pin, measured, ack);
            }
            Command::Reload { reply } => {
                let result = self.reload().await;
                let _ = reply.send(self.scrub_result(result));
            }
            Command::Patch { patch, reply } => {
                let result = self.patch(patch).await;
                let _ = reply.send(self.scrub_result(result));
            }
            Command::Settings { reply } => {
                let result = Ok(self.settings());
                let _ = reply.send(self.scrub_result(result));
            }
            Command::AddSubscription { request, reply } => {
                let result = self.add_subscription(request).await;
                let _ = reply.send(self.scrub_result(result));
            }
            Command::EditSubscription { request, reply } => {
                let result = self.edit_subscription(request).await;
                let _ = reply.send(self.scrub_result(result));
            }
            Command::RemoveSubscription { request, reply } => {
                let result = self.remove_subscription(request).await;
                let _ = reply.send(self.scrub_result(result));
            }
            Command::RoutingRules { reply } => {
                let result = Ok(self.routing_rules());
                let _ = reply.send(self.scrub_result(result));
            }
            Command::SetRoutingRules { rules, reply } => {
                let result = self.set_routing_rules(rules).await;
                let _ = reply.send(self.scrub_result(result));
            }
        }
    }

    pub(super) fn scrub_refusal(&self, refusal: Refusal) -> Refusal {
        scrub_refusal(refusal, &config_urls(&self.config))
    }

    fn scrub_result<T>(&self, result: Result<T, Refusal>) -> Result<T, Refusal> {
        result.map_err(|refusal| self.scrub_refusal(refusal))
    }

    /// Закрепляет узел «подписка/имя» или снимает закрепление. Выбор сохраняется в
    /// каталоге состояния и переживает перезапуск.
    #[cfg(test)]
    pub(super) fn set_pin(&mut self, node: Option<&str>) -> Result<Pinned, Refusal> {
        let result = self.set_pin_raw(node);
        self.scrub_result(result)
    }

    fn set_pin_raw(&mut self, node: Option<&str>) -> Result<Pinned, Refusal> {
        if self.speedtest_active {
            return Err(Refusal::Unavailable(
                "идёт тест скорости: закрепление можно изменить после него".to_owned(),
            ));
        }
        let target = match node {
            Some(text) => {
                let target = selection::parse_pin(text).ok_or_else(|| {
                    Refusal::Invalid("узел задаётся как «подписка/имя узла»".to_owned())
                })?;
                let target_id = selection::pin_id(&target);
                let known = self
                    .selector
                    .snapshot(selection::now())
                    .nodes
                    .iter()
                    .any(|node| {
                        node.id == target_id
                            || (node.subscription == target.subscription
                                && node.name == target.node)
                    });
                if !known {
                    return Err(Refusal::NotFound(format!(
                        "узла «{target_id}» нет среди узлов подписок"
                    )));
                }
                Some(target)
            }
            None => None,
        };
        let id = target.as_ref().map(selection::pin_id);
        self.store.save_pin(id.as_deref()).map_err(|error| {
            Refusal::Unavailable(format!("не удалось сохранить закрепление: {error:#}"))
        })?;
        self.selector.set_pin(target);
        self.next_select = Instant::now();
        let urls = config_urls(&self.config);
        let shown = id.as_deref().map(|id| shown_id(id, &urls));
        match &shown {
            Some(id) => info!("узел закреплён вручную: «{id}»"),
            None => info!("закрепление снято, выбор узла автоматический"),
        }
        self.shared.emit(Event::Pin {
            node: shown.clone(),
        });
        Ok(Pinned { node: shown })
    }

    #[cfg(test)]
    pub(super) fn start_update(
        &mut self,
        subscription: Option<&str>,
        reply: tokio::sync::oneshot::Sender<Result<Updates, Refusal>>,
    ) {
        match self.start_update_raw(subscription) {
            Ok(waiting) => self.pending_updates.push(PendingUpdate {
                waiting,
                results: Vec::new(),
                reply,
            }),
            Err(refusal) => {
                let _ = reply.send(Err(self.scrub_refusal(refusal)));
            }
        }
    }

    fn start_update_raw(&mut self, subscription: Option<&str>) -> Result<Vec<String>, Refusal> {
        let names: Vec<String> = match subscription {
            Some(name) => {
                if !self.subs.iter().any(|sub| sub.source.name() == name) {
                    return Err(Refusal::NotFound(format!(
                        "подписки «{name}» нет в настройках"
                    )));
                }
                vec![name.to_owned()]
            }
            None => self
                .subs
                .iter()
                .map(|sub| sub.source.name().to_owned())
                .collect(),
        };
        let now = Instant::now();
        for sub in self
            .subs
            .iter_mut()
            .filter(|sub| names.iter().any(|name| name.as_str() == sub.source.name()))
        {
            if !sub.in_flight {
                sub.due = Some(now);
            }
        }
        info!("обновление подписок по запросу API: {}", names.len());
        Ok(names)
    }

    /// Отдаёт результат обновления подписки ждущим запросам `POST /v1/update`. Сопоставление
    /// по имени: подписки могли переставить, пока шло обновление.
    pub(super) fn complete_updates(&mut self, name: &str, result: &UpdateResult) {
        let mut finished = Vec::new();
        for (position, pending) in self.pending_updates.iter_mut().enumerate() {
            if let Some(slot) = pending
                .waiting
                .iter()
                .position(|waiting| waiting.as_str() == name)
            {
                pending.waiting.remove(slot);
                pending.results.push(result.clone());
                if pending.waiting.is_empty() {
                    finished.push(position);
                }
            }
        }
        for position in finished.into_iter().rev() {
            let pending = self.pending_updates.remove(position);
            let _ = pending.reply.send(Ok(Updates {
                results: pending.results,
            }));
        }
    }

    /// Один шаг выбора: здоровье узлов из observatory, решение движка, закрепление
    /// выбранного узла в балансировщике xray.
    pub(super) async fn select_step(&mut self) {
        let Some(api) = self.connect_api().await else {
            return;
        };
        let statuses = match api.outbound_status().await {
            Ok(statuses) => statuses,
            Err(error) => {
                // xray ответил ошибкой — значит, жив; молчанием считаются тайм-аут и обрыв связи.
                if matches!(error, ApiError::Request { .. }) {
                    self.last_api_ok = Some(Instant::now());
                }
                self.report_api_problem(&error.to_string());
                self.drop_api();
                return;
            }
        };
        self.api_problem.clear();
        self.last_api_ok = Some(Instant::now());
        let health = selection::health(&statuses);
        self.record_checks(&health);
        let decision = self.selector.step(selection::now(), &health);
        self.apply_decision(&api, decision).await;
    }

    /// Записывает новые проверки в историю узлов. Узел ищется по тегу xray, а история
    /// хранится по имени узла: при пересборке конфига теги сдвигаются, история остаётся.
    pub(super) fn record_checks(&mut self, health: &[Health]) {
        let ids: HashMap<String, String> = self
            .selector
            .snapshot(selection::now())
            .nodes
            .into_iter()
            .map(|node| (node.tag, node.id))
            .collect();
        for check in health {
            if let Some(id) = ids.get(&check.tag) {
                self.checks
                    .record(id, check.checked_at, check.alive, check.latency_ms);
            }
        }
    }

    async fn connect_api(&mut self) -> Option<XrayApi> {
        if let Some(api) = &self.xray_api {
            return Some(api.clone());
        }
        match XrayApi::connect(self.api_socket.clone(), API_TIMEOUT).await {
            Ok(api) => {
                self.shared.set_xray(Some(api.clone()));
                self.xray_api = Some(api.clone());
                Some(api)
            }
            Err(error) => {
                self.report_api_problem(&error.to_string());
                None
            }
        }
    }

    fn report_api_problem(&mut self, text: &str) {
        let starting = self
            .xray_started
            .is_some_and(|started| started.elapsed() < API_GRACE);
        let level = if starting {
            Level::Debug
        } else {
            self.api_problem.level(text)
        };
        log::write(level, format_args!("{text}"));
    }

    /// Забывает соединение с API xray: он перезапущен или не отвечает.
    pub(super) fn drop_api(&mut self) {
        self.xray_api = None;
        self.pinned_in_xray = None;
        self.shared.set_xray(None);
        self.shared.set_xray_pin(None);
    }

    /// Сколько API xray молчит; `None`, пока xray не запущен.
    fn api_silence(&self) -> Option<Duration> {
        let started = self.xray_started.filter(|_| self.process.pid().is_some())?;
        let silence = schedule::api_silence(Instant::now(), started, self.last_api_ok);
        Some(silence)
    }

    /// Зависший xray: API молчит дольше порога. Процесс не падает, поэтому его перезапускает
    /// общий путь перезапуска; правила шлюза при этом остаются на месте.
    pub(super) fn check_api_hang(&mut self) {
        if !self.selecting() || self.restart != Restart::Idle {
            return;
        }
        let Some(silence) = self.api_silence() else {
            return;
        };
        if silence <= schedule::api_limit(self.config.selection.check_interval) {
            return;
        }
        warn!("xray не отвечает {} с — перезапускаю", silence.as_secs());
        self.xray_crashes = self.xray_crashes.saturating_add(1);
        self.restart = Restart::Now;
    }

    async fn apply_decision(&mut self, api: &XrayApi, decision: Decision) {
        let urls = config_urls(&self.config);
        let warnings = decision
            .warnings
            .iter()
            .map(|warning| scrub(&format!("выбор узла: {warning}"), &urls))
            .collect::<Vec<_>>()
            .join("; ");
        if warnings.is_empty() {
            self.selection_problem.clear();
        } else {
            let level = self.selection_problem.level(&warnings);
            log::write(level, format_args!("{warnings}"));
        }
        let reason_text = scrub_reason(&decision.reason, &urls);
        if decision.changed || self.last_reason.is_none() {
            self.last_reason = Some(reason_text.clone());
        }
        if decision.changed {
            info!("узел: {reason_text}");
            // Имя закреплённого узла уже стоит в событии как «до → после».
            let reason = match &decision.reason {
                Reason::Pinned { .. } => "закреплён вручную".to_owned(),
                _ => reason_text.clone(),
            };
            self.shared.emit(Event::NodeChanged {
                from: decision
                    .previous_id
                    .as_deref()
                    .map(|id| shown_id(id, &urls)),
                to: decision
                    .selected_id
                    .as_deref()
                    .map(|id| shown_id(id, &urls)),
                reason,
            });
        }
        match decision.selected {
            Some(tag) => {
                if self.pinned_in_xray.as_deref() != Some(tag.as_str()) {
                    match api.pin(plan::BALANCER, &tag).await {
                        Ok(()) => {
                            self.shared.set_xray_pin(Some(tag.clone()));
                            self.pinned_in_xray = Some(tag);
                            self.pin_problem.clear();
                        }
                        Err(error) => {
                            let text = format!("не удалось закрепить узел в xray: {error}");
                            log::write(self.pin_problem.level(&text), format_args!("{text}"));
                            self.drop_api();
                        }
                    }
                }
            }
            None => {
                if self.pinned_in_xray.is_some() && api.unpin(plan::BALANCER).await.is_ok() {
                    self.shared.set_xray_pin(None);
                    self.pinned_in_xray = None;
                }
            }
        }
    }

    /// Обновляет состояние, которое видит API. Один снимок выбора на оба ответа:
    /// Status и Nodes не должны показывать разные мгновения.
    pub(super) fn publish(&self) {
        let snapshot = self.selector.snapshot(selection::now());
        self.shared.publish_status(self.status_of(&snapshot));
        self.shared.publish_nodes(self.nodes_view_of(snapshot));
    }

    #[cfg(test)]
    pub(super) fn status(&self) -> Status {
        self.status_of(&self.selector.snapshot(selection::now()))
    }

    fn status_of(&self, snapshot: &Snapshot) -> Status {
        let urls = config_urls(&self.config);
        let selected = snapshot
            .selected_id
            .as_deref()
            .and_then(|id| snapshot.nodes.iter().find(|node| node.id == id));
        let node = selected.map(|node| CurrentNode {
            id: shown_id(&node.id, &urls),
            subscription: scrub(&node.subscription, &urls),
            name: node.name.clone(),
            latency_ms: node.latency_ms,
            pinned: node.pinned,
            reason: self.last_reason.clone(),
        });
        let (mode, kill_switch) = match self.config.mode {
            Mode::Proxy { .. } => (ApiMode::Proxy, None),
            Mode::Gateway { kill_switch, .. } => (ApiMode::Gateway, Some(kill_switch)),
        };
        let pid = self.process.pid();
        let silence = self.api_silence();
        let limit = schedule::api_limit(self.config.selection.check_interval);
        let stuck = silence.is_some_and(|silence| silence > limit);
        let statuses: Vec<SelectStatus> = snapshot.nodes.iter().map(|node| node.status).collect();
        let tunnel = tunnel_state(
            pid.is_some(),
            stuck,
            selected.map(|node| node.status),
            &statuses,
        );
        let now = now_unix();
        Status {
            version: crate::VERSION.to_owned(),
            mode,
            uptime_secs: 0,
            kill_switch,
            xray: XrayStatus {
                running: pid.is_some(),
                pid,
                restarts: self.xray_crashes,
                api_silent_secs: silence.map(|silence| silence.as_secs()),
                api_stuck: stuck,
            },
            tunnel,
            node,
            subscriptions: self
                .subs
                .iter()
                .map(|sub| subscription_status(sub, now, &urls))
                .collect(),
        }
    }

    #[cfg(test)]
    pub(super) fn nodes_view(&self) -> Nodes {
        self.nodes_view_of(self.selector.snapshot(selection::now()))
    }

    fn nodes_view_of(&self, snapshot: Snapshot) -> Nodes {
        let urls = config_urls(&self.config);
        let selected = snapshot
            .selected_id
            .as_deref()
            .map(|id| shown_id(id, &urls));
        let mut nodes: Vec<ApiNode> = snapshot
            .nodes
            .into_iter()
            .map(|node| {
                // Тег уникален: у одноимённых узлов подробности не перепутаются.
                let info = self.node_details.get(&node.tag);
                let secrets: &[String] = info.map_or(&[], |info| info.secrets.as_slice());
                // Адрес сервера из текста ошибки убирается до того, как ответ уйдёт наружу.
                let last_error = node
                    .last_error
                    .as_deref()
                    .map(|text| scrub(&details::mask(text, secrets), &urls));
                let checks = self.checks.of(&node.id);
                ApiNode {
                    id: shown_id(&node.id, &urls),
                    subscription: scrub(&node.subscription, &urls),
                    name: node.name.clone(),
                    tag: node.tag,
                    status: match node.status {
                        SelectStatus::Alive => NodeStatus::Alive,
                        SelectStatus::Dead => NodeStatus::Dead,
                        SelectStatus::Unknown => NodeStatus::Unknown,
                    },
                    latency_ms: node.latency_ms,
                    speed_bps: node.speed_bps,
                    speed_at: node.speed_at,
                    failures: node.failures,
                    alive_for_secs: node.alive_for_secs,
                    last_error,
                    selected: node.selected,
                    pinned: node.pinned,
                    uplink_bytes: None,
                    downlink_bytes: None,
                    protocol: info.and_then(|info| info.protocol.clone()),
                    transport: info.and_then(|info| info.transport.clone()),
                    security: info.and_then(|info| info.security.clone()),
                    checks,
                    excluded: false,
                }
            })
            .collect();
        nodes.extend(self.excluded_nodes(&urls));
        Nodes { selected, nodes }
    }

    /// Узлы, которые отсекла маска `deny`. В выборе они не участвуют и xray их не получает;
    /// здесь только имя и подписка, чтобы их можно было показать и снять маску. Собираются
    /// из уже загруженных узлов подписок, отдельно не хранятся.
    fn excluded_nodes(&self, urls: &[&str]) -> Vec<ApiNode> {
        self.subs
            .iter()
            .flat_map(|sub| {
                let config = sub.source.config();
                let subscription = scrub(&config.name, urls);
                sub.nodes
                    .iter()
                    .filter(move |node| config.denies(&node.name))
                    .map(move |node| {
                        let name = node.name.clone();
                        ApiNode {
                            id: format!("{subscription}/{name}"),
                            subscription: subscription.clone(),
                            name,
                            tag: String::new(),
                            status: NodeStatus::Unknown,
                            latency_ms: None,
                            speed_bps: None,
                            speed_at: None,
                            failures: 0,
                            alive_for_secs: None,
                            last_error: None,
                            selected: false,
                            pinned: false,
                            uplink_bytes: None,
                            downlink_bytes: None,
                            protocol: None,
                            transport: None,
                            security: None,
                            checks: Vec::new(),
                            excluded: true,
                        }
                    })
            })
            .collect()
    }
}

/// Состояние туннеля по тому, что видит демон: процесс xray, его API и проверки узлов.
/// `selected` — состояние выбранного узла; `None`, если узел не выбран.
fn tunnel_state(
    running: bool,
    stuck: bool,
    selected: Option<SelectStatus>,
    statuses: &[SelectStatus],
) -> Tunnel {
    if !running {
        return Tunnel::XrayDown;
    }
    if stuck {
        return Tunnel::XrayStuck;
    }
    let alive = statuses.contains(&SelectStatus::Alive);
    let checked = statuses
        .iter()
        .any(|status| *status != SelectStatus::Unknown);
    match selected {
        Some(SelectStatus::Alive) => Tunnel::Working,
        Some(SelectStatus::Unknown) => Tunnel::Checking,
        // Выбор сменится на живой при следующей проверке.
        Some(SelectStatus::Dead) if alive => Tunnel::Checking,
        None if !statuses.is_empty() && !checked => Tunnel::Checking,
        Some(SelectStatus::Dead) | None => Tunnel::NoLiveNodes,
    }
}

/// Почему подписка не отдала узлы: последний ответ провайдера — заглушка. Без заглушки
/// причины нет (ошибку связи или разбора показывает `last_error`).
fn sub_note(sub: &Sub, now: u64) -> Option<String> {
    let device_limit = sub.stub?;
    let expired = sub
        .usage
        .as_ref()
        .map(|usage| usage.expire)
        .filter(|&expire| expire != 0 && expire <= now);
    Some(match expired {
        Some(expire) => format!("истекла {}", format_date(expire, local_zone())),
        None if device_limit => "лимит устройств".to_owned(),
        None => "провайдер не отдал узлы".to_owned(),
    })
}

fn subscription_status(sub: &Sub, now: u64, urls: &[&str]) -> SubscriptionStatus {
    let config = sub.source.config();
    SubscriptionStatus {
        name: sub.source.name().to_owned(),
        url: config.masked_url(),
        title: sub.title.as_deref().map(|title| scrub(title, urls)),
        used_bytes: sub.usage.as_ref().map(Usage::used),
        total_bytes: sub.usage.as_ref().map(|usage| usage.total),
        expire: sub.usage.as_ref().map(|usage| usage.expire),
        nodes: sub.nodes.len(),
        updated_at: sub.updated_at,
        next_update: sub.next_update,
        last_error: sub.last_error.as_deref().map(|error| scrub(error, urls)),
        updating: sub.in_flight,
        app: config.app.as_str().to_owned(),
        platform: config.platform.as_str().to_owned(),
        update_interval_secs: config.update_interval.map(|interval| interval.as_secs()),
        cut: sub
            .nodes
            .iter()
            .filter(|node| !config.allows(&node.name))
            .count(),
        note: sub_note(sub, now),
        announce: sub
            .announce
            .as_deref()
            .map(|announce| scrub(announce, urls)),
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::path::PathBuf;

    use raycat_config::{Config, Env};
    use raycat_proto::SpeedtestRequest;
    use raycat_select::Warning;
    use tokio::sync::oneshot;

    use super::*;
    use crate::api::Shared;
    use crate::daemon::ConfigFile;
    use crate::speedtest;
    use crate::store::Store;
    use crate::testing::TempDir;

    fn run<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    fn daemon(names: &[&str], temp: &TempDir) -> Daemon {
        let mut text = String::new();
        for name in names {
            let _ = write!(
                text,
                "[[subscription]]\nname = \"{name}\"\nurl = \"https://{name}.example.com/sub/token1234\"\napp = \"happ\"\nplatform = \"windows\"\n"
            );
        }
        let config = Config::from_toml_str(&text, &Env::new()).unwrap();
        let store = Store::open(temp.path().to_path_buf()).unwrap();
        let (shared, _commands) = Shared::new(super::super::initial_status(&config));
        Daemon::new(
            config,
            ConfigFile::none(),
            store,
            "0d0af05ee8fd4dc29275718f2ce4dff1",
            PathBuf::from("/run/raycat/xray-api.sock"),
            speedtest::test_inbound(),
            shared,
        )
        .unwrap()
    }

    #[test]
    fn command_settings_and_reload_are_answered_through_the_channel() {
        let temp = TempDir::new("control-settings");
        let mut daemon = daemon(&["a"], &temp);
        run(async {
            let (reply, mut answer) = oneshot::channel();
            daemon.command(Command::Settings { reply }).await;
            let view = answer.try_recv().unwrap().unwrap();
            assert!(view.items.iter().any(|item| item.key == "ru_direct"));
            assert!(
                view.items
                    .iter()
                    .any(|item| item.key == "xhttp_connections")
            );

            let (reply, mut answer) = oneshot::channel();
            daemon.command(Command::Reload { reply }).await;
            let refusal = answer.try_recv().unwrap().unwrap_err();
            assert!(matches!(
                refusal,
                Refusal::NotFound(_) | Refusal::Invalid(_)
            ));

            let request = raycat_proto::SettingsPatch {
                changes: Vec::new(),
                dry_run: true,
            };
            let (reply, mut answer) = oneshot::channel();
            daemon
                .command(Command::Patch {
                    patch: request,
                    reply,
                })
                .await;
            let refusal = answer.try_recv().unwrap().unwrap_err();
            assert!(matches!(refusal, Refusal::NotFound(_)));
        });
    }

    #[test]
    fn command_pin_update_and_speedtest_validate_their_input() {
        let temp = TempDir::new("control-commands");
        let mut daemon = daemon(&["a"], &temp);
        run(async {
            let (reply, mut answer) = oneshot::channel();
            daemon
                .command(Command::Pin {
                    node: Some("без-косой".to_owned()),
                    reply,
                })
                .await;
            let refusal = answer.try_recv().unwrap().unwrap_err();
            assert!(matches!(refusal, Refusal::Invalid(_)));

            let (reply, mut answer) = oneshot::channel();
            daemon.command(Command::Pin { node: None, reply }).await;
            assert_eq!(answer.try_recv().unwrap().unwrap().node, None);

            let (reply, mut answer) = oneshot::channel();
            daemon
                .command(Command::Update {
                    subscription: Some("nope".to_owned()),
                    reply,
                })
                .await;
            let refusal = answer.try_recv().unwrap().unwrap_err();
            assert!(matches!(refusal, Refusal::NotFound(ref text) if text.contains("nope")));
            assert!(daemon.pending_updates.is_empty());

            let (reply, mut answer) = oneshot::channel();
            daemon
                .command(Command::Update {
                    subscription: None,
                    reply,
                })
                .await;
            assert_eq!(daemon.pending_updates.len(), 1);
            let result = UpdateResult {
                subscription: "a".to_owned(),
                ok: true,
                message: "узлов: 1".to_owned(),
                nodes: Some(1),
            };
            daemon.complete_updates("a", &result);
            let updates = answer.try_recv().unwrap().unwrap();
            assert_eq!(updates.results, vec![result]);
            assert!(daemon.pending_updates.is_empty());

            let (reply, mut answer) = oneshot::channel();
            let request = SpeedtestRequest {
                node: None,
                size: 1_000_000,
                streams: Some(1),
                url: None,
            };
            daemon.command(Command::Speedtest { request, reply }).await;
            let refusal = answer.try_recv().unwrap().unwrap_err();
            assert!(matches!(refusal, Refusal::Unavailable(_)));

            let (ack, mut restored) = oneshot::channel();
            daemon
                .command(Command::SpeedtestRestore {
                    pin: None,
                    measured: None,
                    ack,
                })
                .await;
            assert!(restored.try_recv().is_ok());
        });
    }

    #[test]
    fn refusals_scrub_user_supplied_links_and_tokens() {
        let temp = TempDir::new("control-refusal-scrub");
        let mut daemon = daemon(&["a"], &temp);
        let error = daemon
            .set_pin(Some("https://panel.example.com/sub/SECRET1234"))
            .unwrap_err();
        let Refusal::NotFound(text) = error else {
            panic!("ожидался отказ NotFound");
        };
        assert!(!text.contains("SECRET1234"), "{text}");
        assert!(text.contains("<ссылка скрыта>"), "{text}");

        let (reply, mut answer) = oneshot::channel();
        daemon.start_update(Some("https://panel.example.com/sub/SECRET1234"), reply);
        let refusal = answer.try_recv().unwrap().unwrap_err();
        let Refusal::NotFound(text) = refusal else {
            panic!("ожидался отказ NotFound");
        };
        assert!(!text.contains("SECRET1234"), "{text}");
        assert!(text.contains("<ссылка скрыта>"), "{text}");
    }

    #[test]
    fn command_refusals_scrub_configured_url_tokens() {
        let temp = TempDir::new("control-refusal-token");
        let mut daemon = daemon(&["a"], &temp);
        let token = "token1234";
        run(async {
            let (reply, mut answer) = oneshot::channel();
            daemon
                .command(Command::Update {
                    subscription: Some(token.to_owned()),
                    reply,
                })
                .await;
            let refusal = answer.try_recv().unwrap().unwrap_err();
            let Refusal::NotFound(text) = refusal else {
                panic!("ожидался отказ NotFound");
            };
            assert!(!text.contains(token), "{text}");
            assert!(text.contains("…1234"), "{text}");

            let (reply, mut answer) = oneshot::channel();
            daemon
                .command(Command::Pin {
                    node: Some(format!("a/{token}")),
                    reply,
                })
                .await;
            let refusal = answer.try_recv().unwrap().unwrap_err();
            let Refusal::NotFound(text) = refusal else {
                panic!("ожидался отказ NotFound");
            };
            assert!(!text.contains(token), "{text}");
            assert!(text.contains("a/…1234"), "{text}");

            let (reply, mut answer) = oneshot::channel();
            let request = SpeedtestRequest {
                node: Some(format!("a/{token}")),
                size: 1_000_000,
                streams: Some(1),
                url: None,
            };
            daemon.command(Command::Speedtest { request, reply }).await;
            let refusal = answer.try_recv().unwrap().unwrap_err();
            let Refusal::NotFound(text) = refusal else {
                panic!("ожидался отказ NotFound");
            };
            assert!(!text.contains(token), "{text}");
            assert!(text.contains("a/…1234"), "{text}");
        });
    }

    #[test]
    fn status_scrubs_provider_text_even_if_stored_raw() {
        let temp = TempDir::new("control-status-scrub");
        let mut daemon = daemon(&["a"], &temp);
        let url = "https://a.example.com/sub/token1234";
        daemon.subs[0].title = Some(format!("VPN {url} token1234\u{1b}[31m"));
        daemon.subs[0].announce = Some(format!("акция token1234 {url}\u{7}"));
        daemon.subs[0].last_error = Some(format!("сбой {url} token1234"));
        let status = daemon.status();
        let json = serde_json::to_string(&status).unwrap();
        assert!(!json.contains("token1234"), "{json}");
        assert!(!json.contains("https://a.example.com/sub/"), "{json}");
        assert!(!json.chars().any(char::is_control), "{json:?}");
        let shown = &status.subscriptions[0];
        assert!(
            shown
                .title
                .as_deref()
                .unwrap_or_default()
                .contains("<ссылка скрыта>")
        );
        assert!(
            shown
                .announce
                .as_deref()
                .unwrap_or_default()
                .contains("<ссылка скрыта>")
        );
        assert!(
            shown
                .last_error
                .as_deref()
                .unwrap_or_default()
                .contains("<ссылка скрыта>")
        );
    }

    #[test]
    fn check_api_hang_restarts_only_a_selected_xray_over_the_api_limit() {
        let temp = TempDir::new("control-hang");
        let mut daemon = daemon(&["a"], &temp);
        daemon.xray_current = true;
        daemon.process.set_test_pid(Some(4242));

        // Процесс уже отмечен запущенным, но время старта ещё не записано.
        daemon.check_api_hang();
        assert_eq!(daemon.restart, Restart::Idle);

        daemon.xray_started = Some(Instant::now());
        daemon.check_api_hang();
        assert_eq!(daemon.restart, Restart::Idle);

        daemon.config.selection.check_interval = Duration::from_secs(30);
        daemon.xray_started = Some(Instant::now() - Duration::from_secs(120));
        daemon.check_api_hang();
        assert_eq!(daemon.restart, Restart::Now);
        assert_eq!(daemon.xray_crashes, 1);

        // Пока перезапуск уже запланирован, счётчик не растёт повторно.
        daemon.check_api_hang();
        assert_eq!(daemon.xray_crashes, 1);

        // Свежий ответ API снимает подозрение.
        daemon.restart = Restart::Idle;
        daemon.last_api_ok = Some(Instant::now() - Duration::from_secs(10));
        daemon.check_api_hang();
        assert_eq!(daemon.restart, Restart::Idle);

        // Запущенный процесс без текущего конфига не выбирает узлы.
        daemon.xray_current = false;
        daemon.last_api_ok = None;
        daemon.check_api_hang();
        assert_eq!(daemon.restart, Restart::Idle);
    }

    async fn fake_api(temp: &TempDir) -> XrayApi {
        let socket = temp.path().join("xray-api.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                tokio::time::sleep(Duration::from_secs(5)).await;
                drop(stream);
            }
        });
        XrayApi::connect(socket, Duration::from_secs(1))
            .await
            .unwrap()
    }

    #[test]
    fn apply_decision_emits_events_and_records_warnings_without_network_calls() {
        let temp = TempDir::new("control-decision");
        let mut daemon = daemon(&["a"], &temp);
        let mut events = daemon.shared.subscribe();
        let api = run(fake_api(&temp));

        let warning = format!(
            "выбор узла: {}",
            Warning::PinNotFound {
                subscription: "a".to_owned(),
                node: "Nope".to_owned(),
            }
        );
        let decision = Decision {
            selected: None,
            selected_id: None,
            previous: Some("a/Old".to_owned()),
            previous_id: Some("a/Old".to_owned()),
            changed: true,
            reason: Reason::NoCandidates,
            warnings: vec![Warning::PinNotFound {
                subscription: "a".to_owned(),
                node: "Nope".to_owned(),
            }],
        };
        run(daemon.apply_decision(&api, decision));
        assert_eq!(daemon.last_reason.as_deref(), Some("нет узлов для выбора"));
        let mut latch = daemon.selection_problem.clone();
        assert_eq!(latch.level(&warning), Level::Debug);
        assert!(matches!(
            events.try_recv().unwrap(),
            Event::NodeChanged { from, to, reason }
                if from.as_deref() == Some("a/Old") && to.is_none() && reason == "нет узлов для выбора"
        ));

        // Уже закреплённый в xray тег не требует RPC; для Pinned событие говорит
        // «закреплён вручную», хотя причина в API длиннее.
        daemon.pinned_in_xray = Some("node-001-main".to_owned());
        let decision = Decision {
            selected: Some("node-001-main".to_owned()),
            selected_id: Some("a/One".to_owned()),
            previous: Some("a/Old".to_owned()),
            previous_id: Some("a/Old".to_owned()),
            changed: true,
            reason: Reason::Pinned {
                node: "One".to_owned(),
            },
            warnings: Vec::new(),
        };
        run(daemon.apply_decision(&api, decision));
        assert_eq!(
            daemon.last_reason.as_deref(),
            Some("закреплён вручную: «One»")
        );
        assert!(matches!(
            events.try_recv().unwrap(),
            Event::NodeChanged { reason, .. } if reason == "закреплён вручную"
        ));
    }

    #[test]
    fn the_tunnel_state_follows_xray_and_the_selected_node() {
        use SelectStatus::{Alive, Dead, Unknown};
        let cases = [
            (
                tunnel_state(false, false, Some(Alive), &[Alive]),
                Tunnel::XrayDown,
            ),
            (
                tunnel_state(true, true, Some(Alive), &[Alive]),
                Tunnel::XrayStuck,
            ),
            (
                tunnel_state(true, false, Some(Alive), &[Alive, Dead]),
                Tunnel::Working,
            ),
            (
                tunnel_state(true, false, Some(Dead), &[Dead, Dead]),
                Tunnel::NoLiveNodes,
            ),
            (
                tunnel_state(true, false, Some(Dead), &[Dead, Alive]),
                Tunnel::Checking,
            ),
            (
                tunnel_state(true, false, Some(Unknown), &[Unknown]),
                Tunnel::Checking,
            ),
            (tunnel_state(true, false, None, &[]), Tunnel::NoLiveNodes),
            (
                tunnel_state(true, false, None, &[Unknown, Unknown]),
                Tunnel::Checking,
            ),
            (
                tunnel_state(true, false, None, &[Dead]),
                Tunnel::NoLiveNodes,
            ),
        ];
        for (actual, expected) in cases {
            assert_eq!(actual, expected);
        }
    }
}
