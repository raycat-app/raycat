//! Перечитывание настроек без перезапуска raycat. Файл читается и проверяется целиком.
//! Ключи, которые применяются на лету, идут тем же путём, что обновление подписки: конфиг
//! xray собирается из кэша, и xray перезапускается, только если его конфиг изменился.
//! Остальные ключи демон держит прежними до перезапуска (см. `restart_keys`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use raycat_config::edit::{self, Change, Target};
use raycat_config::{Action, Config, Env, LogLevel, Mode, Subscription, format_duration};
use raycat_netfilter::Rules;
use raycat_proto::{
    Reloaded, RoutingRuleSpec, RoutingRules, SettingChange, SettingItem, SettingValue,
    SettingsPatch, SettingsView, SubscriptionAdd, SubscriptionEdit, SubscriptionRef,
    XHTTP_PROVIDER,
};
use raycat_select::Selector;
use tokio::time::Instant;
use toml_edit::Value;

use super::{Daemon, Restart, Sub, stored_pin};
use crate::api::Refusal;
use crate::log::{self, Latch, warn};
use crate::paths;
use crate::plan;
use crate::schedule;
use crate::selection;
use crate::updater::Source;
use crate::util::now_unix;

/// Что `PATCH /v1/settings` умеет менять: таблица и ключ.
const EDITABLE: &[(&str, &str)] = &[
    ("routing", "ru_direct"),
    ("mode", "kill_switch"),
    ("selection", "check_interval"),
    ("selection", "failures"),
    ("selection", "switch_gain"),
    ("selection", "return_delay"),
    ("selection", "prefer_speed"),
    ("selection", "speed_ttl"),
    ("xray", "xhttp_connections"),
    ("log", "level"),
];

/// Ключи подписки, которые меняет `PATCH`: маски.
const SUBSCRIPTION_KEYS: &[&str] = &["allow", "deny", "priority"];

/// Место подписки в списке (с нуля): `PATCH` переставляет блок подписки в файле.
const POSITION: &str = "position";

/// Новое место подписки из запроса.
fn new_place(item: &SettingChange) -> Result<usize, Refusal> {
    let refused = || Refusal::Invalid("место подписки — число от 0".to_owned());
    let SettingValue::Number(number) = item.value else {
        return Err(refused());
    };
    usize::try_from(number).map_err(|_| refused())
}

/// Файл настроек: где лежит и с каким окружением его читать. Перечитывание всегда берёт
/// файл заново, поэтому правка руками и `PATCH` для демона одинаковы.
pub(crate) struct ConfigFile {
    pub(crate) path: Option<PathBuf>,
    pub(crate) env: Env,
    pub(crate) root: bool,
}

impl ConfigFile {
    #[cfg(test)]
    pub(crate) fn none() -> Self {
        Self {
            path: None,
            env: Env::new(),
            root: false,
        }
    }

    fn resolved(&self) -> Option<PathBuf> {
        paths::config_file(self.path.as_deref(), &self.env, Path::exists)
    }

    fn load(&self) -> Result<Config, Refusal> {
        Config::load(self.resolved().as_deref(), &self.env, self.root)
            .map_err(|error| Refusal::Invalid(error.to_string()))
    }

    fn parse(&self, text: &str) -> Result<Config, Refusal> {
        Config::from_toml_str_with_root(text, &self.env, self.root)
            .map_err(|error| Refusal::Invalid(error.to_string()))
    }

    /// Путь файла и его текст: те же root-проверки и лимит 1 `МиБ`, что при загрузке.
    fn text(&self) -> Result<(PathBuf, String), Refusal> {
        let file = self.resolved().ok_or_else(|| {
            Refusal::NotFound(
                "файл настроек не найден: создайте его командой raycat init".to_owned(),
            )
        })?;
        let (text, _) = raycat_config::read_file_text(&file, self.root).map_err(|error| {
            Refusal::Unavailable(format!("не удалось прочитать {}: {error}", file.display()))
        })?;
        Ok((file, text))
    }
}

fn is_proxy(mode: Mode) -> bool {
    matches!(mode, Mode::Proxy { .. })
}

/// Те же подписки по именам, возможно в другом порядке. Порядок меняется на лету.
fn same_names(old: &Config, new: &Config) -> bool {
    old.subscriptions.len() == new.subscriptions.len()
        && old.subscriptions.iter().all(|before| {
            new.subscriptions
                .iter()
                .any(|after| after.name == before.name)
        })
}

/// Подписка та же по адресу, приложению, платформе и устройству: маски можно менять на лету.
fn same_identity(before: &Subscription, after: &Subscription) -> bool {
    before.url == after.url
        && before.app == after.app
        && before.platform == after.platform
        && before.seed == after.seed
}

/// Ключи, которые на лету не меняются: демон держит старые значения, пока не перезапустят
/// raycat. Это единственное место, где такие ключи перечислены.
pub(crate) fn restart_keys(old: &Config, new: &Config) -> Vec<String> {
    let mut keys = Vec::new();
    if is_proxy(old.mode) != is_proxy(new.mode) {
        keys.push("mode.type".to_owned());
    }
    if let (Mode::Proxy { listen: before }, Mode::Proxy { listen: after }) = (old.mode, new.mode)
        && before != after
    {
        keys.push("mode.listen".to_owned());
    }
    if old.proxy_auth != new.proxy_auth {
        keys.push("mode.auth".to_owned());
    }
    if old.device != new.device {
        keys.push("device".to_owned());
    }
    if old.dns != new.dns {
        keys.push("dns".to_owned());
    }
    if old.xray.path != new.xray.path {
        keys.push("xray.path".to_owned());
    }
    if old.xray.memory_limit != new.xray.memory_limit {
        keys.push("xray.memory_limit".to_owned());
    }
    if old.xray.tcp_congestion != new.xray.tcp_congestion {
        keys.push("xray.tcp_congestion".to_owned());
    }
    if same_names(old, new) {
        for before in &old.subscriptions {
            let after = new
                .subscriptions
                .iter()
                .find(|after| after.name == before.name);
            if after.is_some_and(|after| !same_identity(before, after)) {
                keys.push(format!(
                    "subscription.{}: url, app, platform, seed",
                    before.name
                ));
            }
        }
    } else {
        keys.push("subscription (состав)".to_owned());
    }
    keys
}

/// Конфиг, который демон действует после перечитывания: ключи на лету берутся из нового
/// файла, ключи из `restart_keys` остаются прежними.
pub(crate) fn effective(old: &Config, new: &Config) -> Config {
    let mut next = old.clone();
    let same_composition = same_names(old, new);
    let deferred_mode = is_proxy(old.mode) != is_proxy(new.mode)
        || matches!(
            (old.mode, new.mode),
            (Mode::Proxy { listen: before }, Mode::Proxy { listen: after }) if before != after
        );
    // Выходы и локальная сеть проверялись вместе с текущими режимом и составом подписок.
    // Если смена режима/адреса или состава отложена до перезапуска, новые выходы и [lan]
    // могут конфликтовать со старыми портами или ссылаться на ещё не активные подписки.
    let keep_exits_and_lan = deferred_mode || !same_composition;
    next.selection = new.selection.clone();
    next.routing = new.routing.clone();
    if !keep_exits_and_lan {
        next.exits.clone_from(&new.exits);
        next.lan = new.lan.clone();
    }
    next.log = new.log;
    next.warnings.clone_from(&new.warnings);
    next.xray.xhttp_connections = new.xray.xhttp_connections;
    next.mode = match (old.mode, new.mode) {
        (Mode::Gateway { lan: old_lan, .. }, Mode::Gateway { kill_switch, lan }) => {
            // Переключатель kill_switch применяется на лету, а флаг LAN вместе с [lan]
            // и выходами ждёт перезапуска режима или состава подписок.
            Mode::Gateway {
                kill_switch,
                lan: if keep_exits_and_lan { old_lan } else { lan },
            }
        }
        (Mode::Proxy { listen: before }, Mode::Proxy { listen: after }) if before == after => {
            new.mode
        }
        _ => old.mode,
    };
    if same_composition {
        next.subscriptions = new
            .subscriptions
            .iter()
            .filter_map(|after| {
                let before = old
                    .subscriptions
                    .iter()
                    .find(|before| before.name == after.name)?;
                Some(if same_identity(before, after) {
                    Subscription {
                        allow: after.allow.clone(),
                        deny: after.deny.clone(),
                        priority: after.priority.clone(),
                        update_interval: after.update_interval,
                        ..before.clone()
                    }
                } else {
                    before.clone()
                })
            })
            .collect();
    }
    next
}

/// Порядок подписок из конфига: соответствие по имени, а не по позиции. Подписки без
/// записи в конфиге остаются в конце.
fn follow_order(subs: &mut [Sub], config: &Config) {
    subs.sort_by_key(|sub| {
        let name = sub.source.name();
        config
            .subscriptions
            .iter()
            .position(|subscription| subscription.name == name)
            .unwrap_or(usize::MAX)
    });
}

fn toml_value(value: &SettingValue) -> Value {
    match value {
        SettingValue::Bool(flag) => Value::from(*flag),
        SettingValue::Number(number) => Value::from(*number),
        SettingValue::Text(text) => Value::from(text.as_str()),
        SettingValue::Texts(texts) => {
            let mut array = toml_edit::Array::new();
            for text in texts {
                array.push(text.as_str());
            }
            Value::Array(array)
        }
    }
}

/// «Как у провайдера» для `xhttp_connections` значит убрать ключ из файла.
fn is_provider_choice(item: &SettingChange) -> bool {
    item.table.as_deref() == Some("xray")
        && item.key == "xhttp_connections"
        && item.value == SettingValue::Text(XHTTP_PROVIDER.to_owned())
}

/// Пустой список масок тоже убирает ключ: `deny = []` в файле ничего не значит.
fn is_empty_list(item: &SettingChange) -> bool {
    matches!(&item.value, SettingValue::Texts(texts) if texts.is_empty())
}

/// Изменение из запроса: только ключи из списков выше, иначе отказ до записи.
fn change(item: &SettingChange) -> Result<Change, Refusal> {
    let value = if is_provider_choice(item) || is_empty_list(item) {
        None
    } else {
        Some(toml_value(&item.value))
    };
    if let Some(name) = &item.subscription {
        let key = SUBSCRIPTION_KEYS
            .iter()
            .copied()
            .find(|key| *key == item.key)
            .ok_or_else(|| {
                Refusal::Invalid(format!("«{}» подписки нельзя менять через API", item.key))
            })?;
        return Ok(Change {
            target: Target::Subscription(name.clone()),
            key,
            value,
        });
    }
    let (table, key) = EDITABLE
        .iter()
        .copied()
        .find(|(table, key)| Some(*table) == item.table.as_deref() && *key == item.key)
        .ok_or_else(|| {
            let place = item.table.as_deref().unwrap_or("");
            Refusal::Invalid(format!("«{place}.{}» нельзя менять через API", item.key))
        })?;
    Ok(Change {
        target: Target::Table(table),
        key,
        value,
    })
}

/// Файл записан, а применить не вышло: ответ говорит именно это, значения в файле новые.
fn unapplied(refusal: Refusal) -> Refusal {
    let text = match refusal {
        Refusal::NotFound(text) | Refusal::Invalid(text) | Refusal::Unavailable(text) => text,
    };
    Refusal::Unavailable(format!("сохранено, но не применено: {text}"))
}

fn level_name(level: LogLevel) -> &'static str {
    match level {
        LogLevel::Error => "error",
        LogLevel::Warn => "warn",
        LogLevel::Info => "info",
        LogLevel::Debug => "debug",
    }
}

fn item(text: &str, target: Target, key: &'static str, value: SettingValue) -> SettingItem {
    let source = if edit::has_key(text, &target, key) {
        "из файла"
    } else {
        "по умолчанию"
    };
    let (table, subscription) = match target {
        Target::Table(table) => (Some(table.to_owned()), None),
        Target::Subscription(name) => (None, Some(name)),
    };
    SettingItem {
        table,
        subscription,
        key: key.to_owned(),
        value,
        source: source.to_owned(),
    }
}

/// Что было у подписки до применения настроек: источник и расписание.
struct SubSnapshot {
    name: String,
    source: Arc<Source>,
    due: Option<Instant>,
    next_update: Option<u64>,
    interval_epoch: u64,
}

/// Снимок изменяемого `apply_config` состояния для отката при ошибке `reconcile`.
struct ApplySnapshot {
    config: Config,
    gateway: Option<Rules>,
    selector: Selector,
    subs: Vec<SubSnapshot>,
    next_select: Instant,
    applied: Option<Vec<u8>>,
    applied_nodes: usize,
    restart: Restart,
    xray_current: bool,
    provider_digest: Option<u64>,
    plan_problem: Latch,
    udp_buffers_checked: bool,
    log_level: LogLevel,
    node_details: HashMap<String, super::details::Details>,
}

impl Daemon {
    fn capture_apply_snapshot(&self) -> ApplySnapshot {
        ApplySnapshot {
            config: self.config.clone(),
            gateway: self.gateway.clone(),
            selector: self.selector.clone(),
            subs: self
                .subs
                .iter()
                .map(|sub| SubSnapshot {
                    name: sub.source.name().to_owned(),
                    source: Arc::clone(&sub.source),
                    due: sub.due,
                    next_update: sub.next_update,
                    interval_epoch: sub.interval_epoch,
                })
                .collect(),
            next_select: self.next_select,
            applied: self.applied.clone(),
            applied_nodes: self.applied_nodes,
            restart: self.restart,
            xray_current: self.xray_current,
            provider_digest: self.provider_digest,
            plan_problem: self.plan_problem.clone(),
            udp_buffers_checked: self.udp_buffers_checked,
            log_level: self.config.log.level,
            node_details: self.node_details.clone(),
        }
    }

    /// Возвращает состояние к снимку. Правила перехвата возвращаются отдельной обратной
    /// заменой netfilter; если она не удалась, поле `gateway` не подменяется, чтобы не
    /// скрывать фактически оставшиеся новые правила.
    async fn rollback_apply(
        &mut self,
        snapshot: ApplySnapshot,
        gateway_changed: bool,
    ) -> Option<String> {
        let gateway_error = if gateway_changed {
            let current = self.gateway.clone();
            let previous = snapshot.gateway.clone();
            let result = match (current.as_ref(), previous.as_ref()) {
                (Some(new), Some(old)) => self.replace_gateway(new, old).await,
                (Some(new), None) => self.remove_gateway(new).await,
                (None, Some(old)) => self.install_gateway(old).await,
                (None, None) => Ok(()),
            };
            result.err().map(|error| format!("{error:#}"))
        } else {
            None
        };
        let ApplySnapshot {
            config,
            gateway,
            selector,
            subs,
            next_select,
            applied,
            applied_nodes,
            restart,
            xray_current,
            provider_digest,
            plan_problem,
            udp_buffers_checked,
            log_level,
            node_details,
        } = snapshot;
        let mut store_restore = Vec::new();
        for old in &subs {
            if let Some(sub) = self
                .subs
                .iter_mut()
                .find(|sub| sub.source.name() == old.name)
            {
                if sub.next_update != old.next_update {
                    store_restore.push((old.name.clone(), old.next_update.unwrap_or(0)));
                }
                sub.source = Arc::clone(&old.source);
                sub.due = old.due;
                sub.next_update = old.next_update;
                sub.interval_epoch = old.interval_epoch;
            }
        }
        self.subs.sort_by_key(|sub| {
            subs.iter()
                .position(|old| old.name == sub.source.name())
                .unwrap_or(usize::MAX)
        });
        for (name, next) in store_restore {
            if let Err(error) = self.store.update_next_update(&name, next) {
                warn!("подписка «{name}»: не удалось вернуть прежнее расписание: {error:#}");
            }
        }
        if gateway_error.is_none() {
            self.gateway = gateway;
        }
        self.config = config;
        self.selector = selector;
        self.next_select = next_select;
        self.applied = applied;
        self.applied_nodes = applied_nodes;
        self.restart = restart;
        self.xray_current = xray_current;
        self.provider_digest = provider_digest;
        self.plan_problem = plan_problem;
        self.udp_buffers_checked = udp_buffers_checked;
        self.node_details = node_details;
        log::init(log_level.into());
        gateway_error
    }

    /// Правила перехвата, которые нужны действующему `effective`-конфигу. Если секция
    /// `[lan]` не менялась, уже определённая сеть переиспользуется без новых `ip`/`/proc`
    /// запросов; иначе расчёт уходит в blocking-задачу с дедлайном netfilter.
    async fn target_gateway_rules(&mut self, effective: &Config) -> Result<Option<Rules>, Refusal> {
        let reuse_rules = effective.lan == self.config.lan
            && match effective.mode {
                Mode::Proxy { .. } | Mode::Gateway { lan: false, .. } => true,
                Mode::Gateway { lan: true, .. } => self
                    .gateway
                    .as_ref()
                    .and_then(|rules| rules.lan.as_ref())
                    .is_some(),
            };
        if reuse_rules {
            plan::gateway_rules_reusing(effective, self.gateway.as_ref())
                .map_err(|error| Refusal::Invalid(format!("{error:#}")))
        } else {
            let config = effective.clone();
            self.netfilter
                .run(
                    "расчёт правил перехвата",
                    super::NETFILTER_TIMEOUT,
                    move |deadline| plan::gateway_rules_until(&config, deadline),
                )
                .await
                .map_err(|error| Refusal::Invalid(format!("{error:#}")))
        }
    }

    /// Применяет проверенный конфиг. Ключи на лету — сразу; остальные попадают в ответ.
    pub(super) async fn apply_config(&mut self, next: &Config) -> Result<Reloaded, Refusal> {
        let restart_required = restart_keys(&self.config, next);
        let effective = effective(&self.config, next);
        if effective == self.config {
            return Ok(Reloaded {
                changed: false,
                xray_restart: false,
                restart_required,
            });
        }
        // Предыдущая проверка guard может менять правила LAN и держит очередь netfilter:
        // забираем её результат до расчёта и замены правил.
        self.finish_guard().await;
        let previous_config = self.config.clone();
        let rules = self.target_gateway_rules(&effective).await?;
        // Источники собираются по имени подписки: позиция в `self.subs` здесь ещё старая.
        let mut sources: Vec<(String, Arc<Source>)> = Vec::new();
        for sub in &self.subs {
            let name = sub.source.name();
            if let Some(subscription) = effective
                .subscriptions
                .iter()
                .find(|subscription| subscription.name == name)
                && sub.source.config() != subscription
            {
                let source = Source::new(&effective, subscription, &self.machine_id)
                    .map_err(|error| Refusal::Invalid(format!("{error:#}")))?;
                sources.push((name.to_owned(), Arc::new(source)));
            }
        }
        let snapshot = self.capture_apply_snapshot();
        // Новые правила встают до того, как старые сняты: иначе трафик на время идёт мимо
        // kill switch. Если замена не удалась, старые правила, конфиг и порядок подписок
        // остаются как были.
        let mut gateway_changed = false;
        if rules != self.gateway {
            #[cfg(test)]
            {
                if let Some(text) = self.rules_refusal {
                    return Err(Refusal::Unavailable(text.to_owned()));
                }
            }
            let previous = self.gateway.clone();
            let changed = match (previous.as_ref(), &rules) {
                (Some(old), Some(new)) => self.replace_gateway(old, new).await,
                (None, Some(new)) => self.install_gateway(new).await,
                (Some(old), None) => self.remove_gateway(old).await,
                (None, None) => Ok(()),
            };
            changed.map_err(|error| Refusal::Unavailable(format!("{error:#}")))?;
            self.gateway = rules;
            gateway_changed = true;
        }
        for (name, source) in sources {
            if let Some(sub) = self.subs.iter_mut().find(|sub| sub.source.name() == name) {
                sub.source = source;
            }
        }
        // Порядок — только после успешной замены правил, вместе с конфигом.
        follow_order(&mut self.subs, &effective);
        if effective.log.level != self.config.log.level {
            log::init(effective.log.level.into());
        }
        let pin = stored_pin(&self.store, &effective);
        let mut selection_settings = selection::settings(&effective, pin);
        if self.speedtest_active {
            // Временное закрепление теста скорости не должно перетираться
            // закреплением из файла/настроек до его завершения.
            selection_settings
                .pin
                .clone_from(&self.selector.settings().pin);
        }
        self.selector.set_settings(selection_settings);
        self.next_select = Instant::now();
        self.reschedule_subscriptions(&previous_config, &effective);
        self.config = effective;
        let xray_restart = match self.reconcile() {
            Ok(restart) => restart,
            Err(error) => {
                let rollback_error = self.rollback_apply(snapshot, gateway_changed).await;
                return Err(match rollback_error {
                    Some(text) => {
                        let original = match error {
                            Refusal::NotFound(text)
                            | Refusal::Invalid(text)
                            | Refusal::Unavailable(text) => text,
                        };
                        Refusal::Unavailable(format!(
                            "{original}; не удалось вернуть прежние правила перехвата: {text}"
                        ))
                    }
                    None => error,
                });
            }
        };
        Ok(Reloaded {
            changed: true,
            xray_restart,
            restart_required,
        })
    }

    /// Пересчитывает сроки подписок после смены `update_interval`. Запрос в полёте
    /// помечается новым поколением: его `finished` посчитает срок уже по новому
    /// интервалу и не перетрёт расписание старым `next_in`.
    fn reschedule_subscriptions(&mut self, old: &Config, new: &Config) {
        let now = Instant::now();
        let now_unix = now_unix();
        for sub in &mut self.subs {
            let name = sub.source.name();
            let Some(before) = old
                .subscriptions
                .iter()
                .find(|subscription| subscription.name == name)
            else {
                continue;
            };
            let Some(after) = new
                .subscriptions
                .iter()
                .find(|subscription| subscription.name == name)
            else {
                continue;
            };
            if before.update_interval == after.update_interval {
                continue;
            }
            sub.interval_epoch = sub.interval_epoch.saturating_add(1);
            if sub.in_flight {
                continue;
            }
            let Some(updated_at) = sub.updated_at else {
                continue;
            };
            if sub.failures > 0 {
                // Пауза повтора после сбоя связи не привязана к обычному интервалу.
                continue;
            }
            let delay = schedule::interval(after.update_interval, sub.provider_interval);
            let next = updated_at.saturating_add(delay.as_secs());
            let wait = Duration::from_secs(next.saturating_sub(now_unix));
            sub.due = Some(now + wait);
            sub.next_update = Some(next);
            if let Err(error) = self.store.update_next_update(name, next) {
                warn!("подписка «{name}»: не удалось сохранить новое расписание: {error:#}");
            }
        }
    }

    /// `POST /v1/reload`: перечитывает файл. Битый файл — ошибка, демон остаётся на старом
    /// конфиге.
    pub(super) async fn reload(&mut self) -> Result<Reloaded, Refusal> {
        let next = self.file.load()?;
        self.apply_config(&next).await
    }

    /// `PATCH /v1/settings`: проверяет новый текст, пишет файл атомарно и применяет его.
    /// Если проверка не прошла, файл не трогается. С `dry_run` файл не пишется и конфиг не
    /// применяется: ответ говорит, что изменилось бы.
    pub(super) async fn patch(&mut self, patch: SettingsPatch) -> Result<Reloaded, Refusal> {
        let (target, source) = self.file.text()?;
        let (places, changes): (Vec<SettingChange>, Vec<SettingChange>) = patch
            .changes
            .into_iter()
            .partition(|item| item.key == POSITION && item.subscription.is_some());
        let mut text = source;
        for item in &places {
            let to = new_place(item)?;
            let name = item.subscription.as_deref().unwrap_or_default();
            text = edit::move_subscription(&text, name, to)
                .map_err(|error| Refusal::Invalid(error.to_string()))?;
        }
        let changes = changes.iter().map(change).collect::<Result<Vec<_>, _>>()?;
        let edited =
            edit::apply(&text, &changes).map_err(|error| Refusal::Invalid(error.to_string()))?;
        let next = self.file.parse(&edited)?;
        if patch.dry_run {
            edit::writable(&target).map_err(|error| Refusal::Unavailable(error.to_string()))?;
            return self.preview(&next);
        }
        edit::write(&target, &edited).map_err(|error| Refusal::Unavailable(error.to_string()))?;
        self.apply_config(&next).await.map_err(unapplied)
    }

    async fn save_edited(
        &mut self,
        target: &Path,
        edited: &str,
        next: Config,
    ) -> Result<Reloaded, Refusal> {
        edit::write(target, edited).map_err(|error| Refusal::Unavailable(error.to_string()))?;
        self.apply_config(&next).await.map_err(unapplied)
    }

    pub(super) async fn add_subscription(
        &mut self,
        request: SubscriptionAdd,
    ) -> Result<Reloaded, Refusal> {
        let (target, source) = self.file.text()?;
        let edited = edit::add_subscription(
            &source,
            &request.name,
            &request.url,
            &request.app,
            &request.platform,
        )
        .map_err(|error| Refusal::Invalid(error.to_string()))?;
        let next = self.file.parse(&edited)?;
        self.save_edited(&target, &edited, next).await
    }

    pub(super) async fn edit_subscription(
        &mut self,
        request: SubscriptionEdit,
    ) -> Result<Reloaded, Refusal> {
        let url = request.url.as_deref().filter(|url| !url.trim().is_empty());
        if url.is_none() && request.app.is_none() && request.platform.is_none() {
            return Err(Refusal::Invalid("нечего менять в подписке".to_owned()));
        }
        let (target, source) = self.file.text()?;
        let edited = edit::edit_subscription(
            &source,
            &request.name,
            url,
            request.app.as_deref(),
            request.platform.as_deref(),
        )
        .map_err(|error| Refusal::Invalid(error.to_string()))?;
        let next = self.file.parse(&edited)?;
        self.save_edited(&target, &edited, next).await
    }

    pub(super) async fn remove_subscription(
        &mut self,
        request: SubscriptionRef,
    ) -> Result<Reloaded, Refusal> {
        let (target, source) = self.file.text()?;
        let edited = edit::remove_subscription(&source, &request.name)
            .map_err(|error| Refusal::Invalid(error.to_string()))?;
        let next = self.file.parse(&edited)?;
        self.save_edited(&target, &edited, next).await
    }

    pub(super) fn routing_rules(&self) -> RoutingRules {
        RoutingRules {
            rules: self
                .config
                .routing
                .rules
                .iter()
                .map(|rule| RoutingRuleSpec {
                    action: match rule.action {
                        Action::Direct => "direct",
                        Action::Proxy => "proxy",
                        Action::Block => "block",
                    }
                    .to_owned(),
                    domains: rule
                        .domains
                        .iter()
                        .map(|domain| {
                            if domain.subdomains {
                                format!("*.{}", domain.name)
                            } else {
                                domain.name.clone()
                            }
                        })
                        .collect(),
                    ips: rule.ips.iter().map(ToString::to_string).collect(),
                })
                .collect(),
        }
    }

    pub(super) async fn set_routing_rules(
        &mut self,
        rules: RoutingRules,
    ) -> Result<Reloaded, Refusal> {
        let rules: Vec<edit::RuleEdit> = rules
            .rules
            .into_iter()
            .map(|rule| edit::RuleEdit {
                action: rule.action,
                domains: rule.domains,
                ips: rule.ips,
            })
            .collect();
        let (target, source) = self.file.text()?;
        let edited = edit::set_rules(&source, &rules)
            .map_err(|error| Refusal::Invalid(error.to_string()))?;
        let next = self.file.parse(&edited)?;
        self.save_edited(&target, &edited, next).await
    }

    /// Что сделал бы `apply_config(next)`, без записи и применения.
    fn preview(&self, next: &Config) -> Result<Reloaded, Refusal> {
        let restart_required = restart_keys(&self.config, next);
        let effective = effective(&self.config, next);
        let changed = effective != self.config;
        let xray_restart =
            changed && self.applied.as_deref() != Some(self.xray_config(&effective)?.as_slice());
        Ok(Reloaded {
            changed,
            xray_restart,
            restart_required,
        })
    }

    /// Конфиг xray, который собрала бы `config` из нынешних узлов подписок. Как в `reconcile`,
    /// только без записи и без перезапуска.
    fn xray_config(&self, config: &Config) -> Result<Vec<u8>, Refusal> {
        let inputs: Vec<_> = config
            .subscriptions
            .iter()
            .filter_map(|subscription| {
                let sub = self
                    .subs
                    .iter()
                    .find(|sub| sub.source.name() == subscription.name)?;
                Some((subscription, sub.nodes.as_slice(), sub.routing.as_ref()))
            })
            .collect();
        let plan = plan::compile_config(
            config,
            &inputs,
            &self.api_socket,
            self.speedtest.clone(),
            self.tcp_congestion.as_deref(),
        )
        .map_err(|error| Refusal::Invalid(format!("{error:#}")))?;
        Ok(plan.json)
    }

    /// `GET /v1/settings`: значения, которые можно менять через API, и откуда они взяты.
    pub(super) fn settings(&self) -> SettingsView {
        let text = self.file.text().map(|(_, text)| text).unwrap_or_default();
        let config = &self.config;
        let mut items = vec![
            item(
                &text,
                Target::Table("routing"),
                "ru_direct",
                SettingValue::Bool(config.routing.ru_direct),
            ),
            item(
                &text,
                Target::Table("selection"),
                "check_interval",
                SettingValue::Text(format_duration(config.selection.check_interval)),
            ),
            item(
                &text,
                Target::Table("selection"),
                "failures",
                SettingValue::Number(i64::from(config.selection.failures)),
            ),
            item(
                &text,
                Target::Table("selection"),
                "switch_gain",
                SettingValue::Text(format_duration(config.selection.switch_gain)),
            ),
            item(
                &text,
                Target::Table("selection"),
                "return_delay",
                SettingValue::Text(format_duration(config.selection.return_delay)),
            ),
            item(
                &text,
                Target::Table("selection"),
                "prefer_speed",
                SettingValue::Bool(config.selection.prefer_speed),
            ),
            item(
                &text,
                Target::Table("selection"),
                "speed_ttl",
                SettingValue::Text(format_duration(config.selection.speed_ttl)),
            ),
            item(
                &text,
                Target::Table("log"),
                "level",
                SettingValue::Text(level_name(config.log.level).to_owned()),
            ),
        ];
        if let Mode::Gateway { kill_switch, .. } = config.mode {
            items.push(item(
                &text,
                Target::Table("mode"),
                "kill_switch",
                SettingValue::Bool(kill_switch),
            ));
        }
        // Без ключа форме всё равно нужна строка: её значение — «как у провайдера».
        let connections = match config.xray.xhttp_connections {
            Some(connections) => SettingValue::Number(i64::from(connections)),
            None => SettingValue::Text(XHTTP_PROVIDER.to_owned()),
        };
        items.push(item(
            &text,
            Target::Table("xray"),
            "xhttp_connections",
            connections,
        ));
        for subscription in &config.subscriptions {
            let masks = [
                ("allow", &subscription.allow),
                ("deny", &subscription.deny),
                ("priority", &subscription.priority),
            ];
            for (key, patterns) in masks {
                let texts = patterns
                    .iter()
                    .map(|pattern| pattern.as_str().to_owned())
                    .collect();
                items.push(item(
                    &text,
                    Target::Subscription(subscription.name.clone()),
                    key,
                    SettingValue::Texts(texts),
                ));
            }
        }
        SettingsView { items }
    }
}

#[cfg(test)]
mod tests {
    use raycat_proto::{SettingChange, SettingValue};

    use super::*;

    fn patch_item(table: Option<&str>, key: &str) -> SettingChange {
        SettingChange {
            table: table.map(str::to_owned),
            subscription: None,
            key: key.to_owned(),
            value: SettingValue::Bool(true),
        }
    }

    #[test]
    fn only_the_listed_keys_can_be_changed() {
        assert!(change(&patch_item(Some("routing"), "ru_direct")).is_ok());
        assert!(change(&patch_item(Some("mode"), "kill_switch")).is_ok());
        assert!(change(&patch_item(Some("selection"), "prefer_speed")).is_ok());
        let mut speed_ttl = patch_item(Some("selection"), "speed_ttl");
        speed_ttl.value = SettingValue::Text("6h".to_owned());
        assert!(change(&speed_ttl).is_ok());
        assert!(matches!(
            change(&patch_item(Some("dns"), "resolvers")),
            Err(Refusal::Invalid(_))
        ));
        assert!(matches!(
            change(&patch_item(Some("mode"), "listen")),
            Err(Refusal::Invalid(_))
        ));
        let mut masked = patch_item(None, "deny");
        masked.subscription = Some("main".to_owned());
        assert!(change(&masked).is_ok());
        masked.key = "url".to_owned();
        assert!(matches!(change(&masked), Err(Refusal::Invalid(_))));
    }

    #[test]
    fn only_the_mask_keys_of_a_subscription_are_changed_through_the_api() {
        let mut item = patch_item(None, "allow");
        item.subscription = Some("backup".to_owned());
        let change = change(&item).unwrap();
        assert_eq!(change.target, Target::Subscription("backup".to_owned()));
        assert_eq!(change.key, "allow");
    }

    #[test]
    fn as_provider_removes_the_connections_key() {
        let mut item = patch_item(Some("xray"), "xhttp_connections");
        item.value = SettingValue::Text(XHTTP_PROVIDER.to_owned());
        assert!(change(&item).unwrap().value.is_none());
        item.value = SettingValue::Number(4);
        assert!(change(&item).unwrap().value.is_some());
    }

    #[test]
    fn config_file_text_applies_root_checks_and_the_size_limit() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[[subscription]]\nname = \"main\"\nurl = \"https://example.com/sub/abcd\"\napp = \"happ\"\nplatform = \"windows\"\n",
        )
        .unwrap();
        let file = ConfigFile {
            path: Some(path.clone()),
            env: Env::new(),
            root: true,
        };
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(file.text().is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        if let Err(error) = file.text() {
            panic!("{error:?}");
        }
        std::fs::write(&path, vec![b' '; (1 << 20) + 1]).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let error = file.text().unwrap_err();
        assert!(
            format!("{error:?}").contains("1 МиБ") || format!("{error:?}").contains("больше"),
            "{error:?}"
        );
    }

    #[test]
    fn a_refusal_after_the_write_says_the_file_is_saved() {
        let Refusal::Unavailable(text) = unapplied(Refusal::Invalid("плохо".to_owned()))
        else {
            panic!("ожидался отказ Unavailable");
        };
        assert_eq!(text, "сохранено, но не применено: плохо");
    }

    fn parsed(text: &str) -> Config {
        Config::from_toml_str(text, &Env::new()).unwrap()
    }

    const SUB_A: &str = "[[subscription]]\nname = \"a\"\nurl = \"https://a.example.com/sub/token1234\"\napp = \"happ\"\nplatform = \"windows\"\n";

    #[test]
    fn effective_keeps_old_exits_and_lan_when_mode_or_composition_is_deferred() {
        let old = parsed(&format!(
            "{SUB_A}\n[mode]\ntype = \"proxy\"\nlisten = \"127.0.0.1:7891\"\n\n[[exit]]\nname = \"old\"\nlisten = \"127.0.0.1:7892\"\nsubscription = \"a\"\n"
        ));
        let new = parsed(&format!(
            "{SUB_A}\n[mode]\ntype = \"proxy\"\nlisten = \"127.0.0.1:7890\"\n\n[[exit]]\nname = \"new\"\nlisten = \"127.0.0.1:7891\"\nsubscription = \"a\"\n"
        ));
        assert_eq!(restart_keys(&old, &new), ["mode.listen"]);
        let merged = effective(&old, &new);
        assert_eq!(merged.mode, old.mode);
        assert_eq!(merged.exits, old.exits);
        assert_eq!(merged.lan, old.lan);
        let ports = plan::reserved_ports(&merged);
        assert_eq!(ports.len(), 2);
        assert!(ports.contains(&7891));
        assert!(ports.contains(&7892));
        assert!(!ports.contains(&7890));

        let old_gateway = parsed(&format!(
            "{SUB_A}\n[mode]\ntype = \"gateway\"\nlan = true\nlan_subnets = [\"192.168.10.0/24\"]\n\n[[exit]]\nname = \"old\"\nlisten = \"127.0.0.1:7892\"\nsubscription = \"a\"\n"
        ));
        let new_gateway = parsed(&format!(
            "{SUB_A}[[subscription]]\nname = \"b\"\nurl = \"https://b.example.com/sub/token1234\"\napp = \"happ\"\nplatform = \"windows\"\n\n[mode]\ntype = \"gateway\"\nlan = true\nlan_subnets = [\"192.168.20.0/24\"]\n\n[[exit]]\nname = \"new\"\nlisten = \"127.0.0.1:7893\"\nsources = [\"192.168.20.10/32\"]\nsubscription = \"b\"\n"
        ));
        assert!(
            restart_keys(&old_gateway, &new_gateway)
                .iter()
                .any(|key| key.contains("состав"))
        );
        let merged = effective(&old_gateway, &new_gateway);
        assert_eq!(merged.mode, old_gateway.mode);
        assert_eq!(merged.exits, old_gateway.exits);
        assert_eq!(merged.lan, old_gateway.lan);
        assert_eq!(merged.subscriptions, old_gateway.subscriptions);
    }

    #[test]
    fn deferred_composition_keeps_the_old_gateway_lan_flag_in_both_directions() {
        let old_off = parsed(&format!(
            "{SUB_A}\n[mode]\ntype = \"gateway\"\nlan = false\nkill_switch = true\n"
        ));
        let new_on = parsed(&format!(
            "{SUB_A}[[subscription]]\nname = \"b\"\nurl = \"https://b.example.com/sub/token1234\"\napp = \"happ\"\nplatform = \"windows\"\n\n[mode]\ntype = \"gateway\"\nlan = true\nlan_subnets = [\"192.168.20.0/24\"]\nkill_switch = false\n"
        ));
        assert!(
            restart_keys(&old_off, &new_on)
                .iter()
                .any(|key| key.contains("состав"))
        );
        let merged = effective(&old_off, &new_on);
        assert_eq!(
            merged.mode,
            Mode::Gateway {
                kill_switch: false,
                lan: false,
            },
            "состав подписок отложен: старый lan остаётся, живой kill_switch применяется"
        );
        assert_eq!(merged.lan, old_off.lan);
        assert_eq!(merged.exits, old_off.exits);
        assert_eq!(merged.subscriptions, old_off.subscriptions);

        let old_on = parsed(&format!(
            "{SUB_A}\n[mode]\ntype = \"gateway\"\nlan = true\nlan_subnets = [\"192.168.10.0/24\"]\nkill_switch = false\n"
        ));
        let new_off = parsed(&format!(
            "{SUB_A}[[subscription]]\nname = \"b\"\nurl = \"https://b.example.com/sub/token1234\"\napp = \"happ\"\nplatform = \"windows\"\n\n[mode]\ntype = \"gateway\"\nlan = false\nkill_switch = true\n"
        ));
        let merged = effective(&old_on, &new_off);
        assert_eq!(
            merged.mode,
            Mode::Gateway {
                kill_switch: true,
                lan: true,
            },
            "обратное направление: lan=true тоже остаётся до перезапуска"
        );
        assert_eq!(merged.lan, old_on.lan);
        assert_eq!(merged.exits, old_on.exits);
    }
}
