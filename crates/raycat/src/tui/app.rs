//! Состояние TUI: вкладки, данные демона, курсор, фильтры, журнал и области нажатий
//! мыши. Здесь нет ни терминала, ни сети: клавиши и сообщения меняют состояние, а
//! действия над демоном возвращаются как [`Effect`] и выполняются снаружи.

use std::cmp::Ordering;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use raycat_proto::{
    Event, Node, NodeStatus, Nodes, Pinned, Reloaded, RoutingRuleSpec, RoutingRules, SettingChange,
    SettingItem, SettingValue, SettingsView, SpeedtestProgress, SpeedtestResult, Status, Updates,
    XHTTP_PROVIDER,
};

use raycat_config::names::without_code;
use raycat_config::{Pattern, escape_literal};

use crate::names::{NameStyle, display_name};
use crate::render;
use crate::term::{Term, Tone, char_width, truncate};
use crate::util::sanitize;

use super::canvas::Colors;
use super::prefs::{ColorMode, Prefs, split_masks};

pub(super) const LOG_CAP: usize = 200;
/// Приложения и платформы, которые предлагает форма подписки.
pub(super) const APPS: [&str; 2] = ["happ", "incy"];
pub(super) const ACTIONS: [&str; 3] = ["direct", "proxy", "block"];

pub(super) fn app_label(app: &str) -> &'static str {
    match app {
        "incy" => "INCY",
        _ => "Happ",
    }
}

pub(super) fn platform_options(app: &str) -> &'static [&'static str] {
    if app == "incy" {
        &["android", "desktop"]
    } else {
        &["windows", "android"]
    }
}

pub(super) fn platform_label(platform: &str) -> &'static str {
    match platform {
        "windows" => "Windows",
        "desktop" => "Desktop",
        _ => "Android",
    }
}

pub(super) fn action_label(action: &str) -> &'static str {
    match action {
        "proxy" => "через VPN",
        "block" => "заблокировать",
        _ => "напрямую",
    }
}
/// Сколько последних замеров скорости хранит график на вкладке «Обзор».
pub(super) const SPEED_POINTS: usize = 120;
/// От этой ширины экрана подробности узла стоят справа от таблицы, ниже — окном.
pub(super) const NODE_SPLIT: usize = 120;
const TEXT_WIDTH: usize = 400;
const NOTICE_SECS: u64 = 8;
const RESULT_SECS: u64 = 20;
const FILTER_MAX: usize = 64;
const MASKS_MAX: usize = 512;
const DEFAULT_ROWS: usize = 10;
const WHEEL_ROWS: usize = 3;
const DOUBLE_CLICK: Duration = Duration::from_millis(500);
const RESTART_TEXT: &str = "xray перезапустится: связь прервётся на несколько секунд";
const SPEED_TIMEOUT_TEXT: &str = "Тест скорости не удался: сервер проверки не ответил за 15 с. Попробуйте ещё раз или другой узел";
/// Уровни журнала от подробного к важному: по кругу в порядке этого списка.
pub(super) const LEVELS: [&str; 4] = ["error", "warn", "info", "debug"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Tab {
    Overview,
    Nodes,
    Subscriptions,
    Journal,
    Settings,
}

impl Tab {
    pub(super) const ALL: [Self; 5] = [
        Self::Overview,
        Self::Nodes,
        Self::Subscriptions,
        Self::Journal,
        Self::Settings,
    ];

    pub(super) fn title(self) -> &'static str {
        match self {
            Self::Overview => "Обзор",
            Self::Nodes => "Узлы",
            Self::Subscriptions => "Подписки",
            Self::Journal => "Журнал",
            Self::Settings => "Настройки",
        }
    }
}

/// Что делает нажатие мыши: переключает, выбирает или запускает действие.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Target {
    Tab(Tab),
    NodeRow(usize),
    SubRow(usize),
    Pin,
    Autoselect,
    DeadToggle,
    SubFilter,
    Search,
    ExcludedToggle,
    Sort(SortBy),
    HiddenEdit,
    /// Тест скорости через узел, открытый в подробностях.
    SpeedNode,
    /// Строка «Настроек»: выбор клавишами и кликом по названию или пояснению.
    SettingRow(usize),
    /// Значение строки «Настроек»: переключает, меняет по кругу или открывает поле.
    SettingCell(usize),
    /// Один из уровней журнала на строке «Уровень журнала».
    SettingLevel(&'static str),
    ConfirmYes,
    ConfirmNo,
    /// Плашка клавиши: клик выполняет то же, что нажатие этой клавиши.
    Key(KeyCode),
}

/// Порядок узлов в таблице; `Priority` — порядок из подписок, как его отдаёт демон.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum SortBy {
    #[default]
    Priority,
    Latency,
    Name,
    Subscription,
    Status,
}

impl SortBy {
    fn next(self) -> Self {
        match self {
            Self::Priority => Self::Latency,
            Self::Latency => Self::Name,
            Self::Name => Self::Subscription,
            Self::Subscription => Self::Status,
            Self::Status => Self::Priority,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Priority => "как в подписках",
            Self::Latency => "задержка",
            Self::Name => "имя",
            Self::Subscription => "подписка",
            Self::Status => "статус",
        }
    }
}

/// Область нажатия шириной в одну строку экрана, координаты от левого верхнего угла.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Hit {
    x: u16,
    y: u16,
    width: u16,
    pub(super) target: Target,
}

impl Hit {
    pub(super) fn new(x: usize, y: usize, width: usize, target: Target) -> Self {
        Self {
            x: to_u16(x),
            y: to_u16(y),
            width: to_u16(width),
            target,
        }
    }

    fn contains(self, column: u16, row: u16) -> bool {
        row == self.y && (self.x..self.x.saturating_add(self.width)).contains(&column)
    }
}

fn to_u16(value: usize) -> u16 {
    u16::try_from(value).unwrap_or(u16::MAX)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Link {
    Connecting,
    Up,
    Down {
        reason: String,
        /// Что сделать, если демон сообщил вторую строку.
        hint: Option<String>,
        retry_at: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum InputMode {
    Normal,
    Filter,
    /// Правка масок скрытия.
    Masks,
    /// Правка значения строки «Настроек».
    Field,
    /// Правка списка масок выбранной подписки.
    SubMasks,
    /// Форма добавления или изменения подписки.
    SubForm,
    /// Список своих правил маршрутизации.
    Rules,
    /// Форма правила маршрутизации.
    RuleForm,
    Help,
}

/// Список масок подписки: белый список, чёрный список или предпочтительные узлы.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ListKind {
    Allow,
    Deny,
    Priority,
}

impl ListKind {
    /// Порядок переключения клавишей Tab.
    pub(super) const ALL: [Self; 3] = [Self::Allow, Self::Deny, Self::Priority];

    fn index(self) -> usize {
        Self::ALL
            .iter()
            .position(|kind| *kind == self)
            .unwrap_or_default()
    }

    /// Ключ подписки в API и в файле.
    pub(super) fn key(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
            Self::Priority => "priority",
        }
    }

    pub(super) fn title(self) -> &'static str {
        match self {
            Self::Allow => "allow (только эти узлы)",
            Self::Deny => "deny (не брать эти узлы)",
            Self::Priority => "priority (предпочтительные)",
        }
    }

    fn step(self, forward: bool) -> Self {
        let index = Self::ALL.iter().position(|kind| *kind == self).unwrap_or(0);
        let count = Self::ALL.len();
        let next = if forward {
            (index + 1) % count
        } else {
            (index + count - 1) % count
        };
        Self::ALL[next]
    }
}

/// Правка масок подписки: у каждого из трёх списков свой черновик, Tab переключает
/// список и не теряет введённое.
pub(super) struct SubEdit {
    pub(super) subscription: String,
    pub(super) kind: ListKind,
    /// Текст текущего списка.
    pub(super) text: LineEdit,
    /// Черновики всех списков в порядке `ListKind::ALL`.
    drafts: [String; 3],
    /// Маски, как они сохранены: по ним видно, какие списки изменены.
    originals: [Vec<String>; 3],
}

impl SubEdit {
    /// Изменён ли список относительно сохранённого. Текущий список сравнивается по
    /// живому тексту, остальные — по черновику.
    pub(super) fn dirty(&self, kind: ListKind) -> bool {
        let text = if kind == self.kind {
            self.text.text()
        } else {
            self.drafts[kind.index()].as_str()
        };
        split_masks(text) != self.originals[kind.index()]
    }
}

/// Изменение настроек демона: проверяется, при необходимости спрашивает подтверждение и
/// только потом сохраняется. Исключение узла — тоже такое изменение.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Edit {
    pub(super) changes: Vec<SettingChange>,
    /// Что записать в журнал после сохранения, например «Россия напрямую: вкл».
    pub(super) done: String,
    /// Строка «Настроек», к которой относится ошибка; `None` — исключение узла.
    pub(super) row: Option<usize>,
    /// Что спросить до сохранения, даже если xray не перезапустится.
    pub(super) warn: Option<String>,
}

/// Что подтверждает окно: изменение настроек, удаление подписки или правил.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ConfirmKind {
    Edit(Edit),
    DeleteSubscription(String),
    SaveRules { rules: RoutingRules, done: String },
}

/// Вопрос перед сохранением: Enter применяет изменение, Esc отменяет.
pub(super) struct Confirm {
    pub(super) question: String,
    pub(super) kind: ConfirmKind,
}

/// Изменение подписки через API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SubscriptionAction {
    Add {
        name: String,
        url: String,
        app: String,
        platform: String,
    },
    Edit {
        name: String,
        url: Option<String>,
        app: String,
        platform: String,
    },
    Remove {
        name: String,
    },
}

/// Форма подписки: имя, скрытая ссылка, приложение и платформа.
pub(super) struct SubForm {
    /// Имя изменяемой подписки; `None` — добавляем новую.
    pub(super) editing: Option<String>,
    pub(super) name: LineEdit,
    pub(super) url: LineEdit,
    pub(super) app: usize,
    pub(super) platform: usize,
    pub(super) focus: usize,
    pub(super) error: Option<String>,
}

/// Форма правила маршрутизации: действие, домены и подсети.
pub(super) struct RuleForm {
    /// Индекс изменяемого правила; `None` — новое правило.
    pub(super) editing: Option<usize>,
    pub(super) action: usize,
    pub(super) domains: LineEdit,
    pub(super) ips: LineEdit,
    pub(super) focus: usize,
    pub(super) error: Option<String>,
}

/// Что нужно сделать снаружи состояния; ответ приходит как [`Msg`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Effect {
    Pin(String),
    Unpin,
    Update(Option<String>),
    SavePrefs(Prefs),
    /// Тест скорости через узел; `None` — через текущий.
    SpeedTest(Option<String>),
    CancelSpeedTest,
    /// Настройки демона: их читают для исключений и для вкладки «Настройки».
    LoadSettings,
    /// Проверка изменения без записи: демон говорит, понадобится ли перезапуск xray.
    Check(Edit),
    /// Сохранение изменения в файл и применение.
    Apply(Edit),
    /// Добавить, изменить или удалить подписку.
    Subscription(SubscriptionAction),
    /// Прочитать правила маршрутизации.
    LoadRouting,
    /// Заменить свои правила маршрутизации.
    SetRoutingRules(RoutingRules),
}

/// Строка вкладки «Настройки», в порядке показа.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Setting {
    RuDirect,
    KillSwitch,
    CheckInterval,
    Failures,
    SwitchGain,
    ReturnDelay,
    PreferSpeed,
    SpeedTtl,
    Xhttp,
    LogLevel,
    /// Открывает редактор своих правил маршрутизации.
    Rules,
    /// Значки в именах: настройка вида TUI, а не демона.
    Names,
    /// Палитра TUI: настройка вида TUI, а не демона.
    Colors,
}

impl Setting {
    pub(super) const ALL: [Self; 13] = [
        Self::RuDirect,
        Self::KillSwitch,
        Self::CheckInterval,
        Self::Failures,
        Self::SwitchGain,
        Self::ReturnDelay,
        Self::PreferSpeed,
        Self::SpeedTtl,
        Self::Xhttp,
        Self::LogLevel,
        Self::Rules,
        Self::Names,
        Self::Colors,
    ];

    pub(super) fn title(self) -> &'static str {
        match self {
            Self::RuDirect => "Россия напрямую",
            Self::KillSwitch => "Killswitch",
            Self::CheckInterval => "Проверка узлов каждые",
            Self::Failures => "Сбоев до переключения",
            Self::SwitchGain => "Порог переключения",
            Self::ReturnDelay => "Возврат на приоритетный",
            Self::PreferSpeed => "Скорость при выборе",
            Self::SpeedTtl => "Срок замера скорости",
            Self::Xhttp => "Соединения XHTTP",
            Self::LogLevel => "Уровень журнала",
            Self::Rules => "Правила маршрутизации",
            Self::Names => "Значки в именах",
            Self::Colors => "Цвета",
        }
    }

    /// Пояснение в строке: коротко, что делает настройка.
    pub(super) fn hint(self) -> &'static str {
        match self {
            Self::RuDirect => "российские домены и подсети идут напрямую, мимо VPN",
            Self::KillSwitch => "не пускать трафик мимо VPN, пока он недоступен",
            Self::CheckInterval => "как часто проверять узлы, от 5s до 10m",
            Self::Failures => "проверок подряд без ответа до недоступности",
            Self::SwitchGain => "на сколько узел должен быть быстрее, например 150ms",
            Self::ReturnDelay => "через сколько вернуться на приоритетный узел",
            Self::PreferSpeed => "учитывать свежие замеры скорости при выборе и переключении узла",
            Self::SpeedTtl => "сколько времени замер скорости считается свежим, от 1m до 7d",
            Self::Xhttp => "параллельные соединения для узлов XHTTP, от 1 до 16",
            Self::LogLevel => "что писать в журнал демона: error, warn, info или debug",
            Self::Rules => {
                "свои правила: домены и подсети идут напрямую, через VPN или блокируются"
            }
            Self::Names => "код страны вместо флага, например DE",
            Self::Colors => "auto — по терминалу, 16 или 256 цветов, none — без цвета",
        }
    }

    /// Значение по умолчанию в том виде, как его показывает строка.
    pub(super) fn default_text(self) -> &'static str {
        match self {
            Self::RuDirect => "выкл",
            Self::KillSwitch | Self::PreferSpeed => "вкл",
            Self::CheckInterval => "30s",
            Self::Failures => "3",
            Self::SwitchGain => "150ms",
            Self::ReturnDelay => "5m",
            Self::SpeedTtl => "6h",
            Self::Xhttp => "как у провайдера",
            Self::LogLevel => "info",
            Self::Rules => "нет",
            Self::Names => "код страны",
            Self::Colors => "авто",
        }
    }

    /// Номер строки на экране.
    pub(super) fn row(self) -> usize {
        Self::ALL
            .iter()
            .position(|setting| *setting == self)
            .unwrap_or_default()
    }

    /// Таблица и ключ в файле настроек; `None` — настройка вида TUI.
    fn place(self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::RuDirect => Some(("routing", "ru_direct")),
            Self::KillSwitch => Some(("mode", "kill_switch")),
            Self::CheckInterval => Some(("selection", "check_interval")),
            Self::Failures => Some(("selection", "failures")),
            Self::SwitchGain => Some(("selection", "switch_gain")),
            Self::ReturnDelay => Some(("selection", "return_delay")),
            Self::PreferSpeed => Some(("selection", "prefer_speed")),
            Self::SpeedTtl => Some(("selection", "speed_ttl")),
            Self::Xhttp => Some(("xray", "xhttp_connections")),
            Self::LogLevel => Some(("log", "level")),
            Self::Rules | Self::Names | Self::Colors => None,
        }
    }

    /// Строка относится к виду интерфейса, а не к настройкам демона.
    pub(super) fn is_view(self) -> bool {
        matches!(self, Self::Names | Self::Colors)
    }

    /// Что спросить до сохранения, даже если xray не перезапустится.
    fn warning(self, value: &SettingValue) -> Option<&'static str> {
        if self == Self::KillSwitch && *value == SettingValue::Bool(false) {
            Some("Выключить killswitch: трафик пойдёт мимо VPN, если связь пропадёт")
        } else {
            None
        }
    }
}

/// Что показывает строка «Настроек»: значение, откуда оно взято и можно ли его менять.
pub(super) struct Shown {
    pub(super) value: String,
    pub(super) source: String,
    pub(super) enabled: bool,
}

/// Значение для показа. «Как у провайдера» — отдельная строка, а не число.
fn value_text(value: &SettingValue, setting: Setting) -> String {
    match value {
        SettingValue::Bool(true) => "вкл".to_owned(),
        SettingValue::Bool(false) => "выкл".to_owned(),
        SettingValue::Number(number) => number.to_string(),
        SettingValue::Text(text) => {
            if setting == Setting::Xhttp && text.as_str() == XHTTP_PROVIDER {
                "как у провайдера".to_owned()
            } else {
                text.clone()
            }
        }
        SettingValue::Texts(texts) => texts.join(", "),
    }
}

/// Следующий уровень журнала по кругу; неизвестный начинает с первого.
fn next_level(value: &SettingValue) -> &'static str {
    let current = if let SettingValue::Text(text) = value {
        LEVELS.iter().position(|level| *level == text.as_str())
    } else {
        None
    };
    LEVELS[current.map_or(0, |index| (index + 1) % LEVELS.len())]
}

/// Текст поля в значение строки; `Err` — что не так, по-русски.
fn parse_field(setting: Setting, text: &str) -> Result<SettingValue, &'static str> {
    let number = |problem: &'static str| {
        text.parse::<i64>()
            .map(SettingValue::Number)
            .map_err(|_| problem)
    };
    match setting {
        Setting::Failures => number("нужно целое число, например 3"),
        Setting::Xhttp if text.is_empty() || text.to_lowercase() == "как у провайдера" => {
            Ok(SettingValue::Text(XHTTP_PROVIDER.to_owned()))
        }
        Setting::Xhttp => number("нужно число или «как у провайдера»"),
        _ if text.is_empty() => Err("введите время, например 90s или 5m"),
        _ => Ok(SettingValue::Text(text.to_owned())),
    }
}

pub(super) struct Snapshot {
    pub(super) status: Status,
    pub(super) nodes: Nodes,
    /// Когда снимок получен: по разнице таких моментов меряется скорость.
    pub(super) at: Instant,
}

/// Итог успешного `PATCH /v1/settings`: изменение применено, а свежий вид настроек
/// мог не загрузиться — тогда форма остаётся прежней с предупреждением.
pub(super) struct ApplyOutcome {
    pub(super) reloaded: Reloaded,
    pub(super) view: Result<SettingsView, String>,
}

pub(super) enum Msg {
    /// Поток событий открыт.
    Connected,
    Snapshot(Box<Snapshot>),
    Event(Event),
    Down {
        reason: String,
        retry_in: Duration,
    },
    Pinned(Result<Pinned, String>),
    Updated(Result<Updates, String>),
    Saved(Result<(), String>),
    SpeedProgress(Option<SpeedtestProgress>),
    SpeedDone(Result<SpeedtestResult, String>),
    Settings(Result<SettingsView, String>),
    /// Итог изменения подписки.
    Subscription(Result<Reloaded, String>),
    /// Загруженные правила маршрутизации.
    RoutingRules(Result<RoutingRules, String>),
    /// Итог сохранения правил маршрутизации.
    RoutingDone(Result<Reloaded, String>),
    /// Итог проверки изменения без записи.
    Checked {
        edit: Edit,
        result: Result<Reloaded, String>,
    },
    /// Итог сохранения: изменение применено или нет; свежие настройки — отдельно.
    Applied {
        edit: Edit,
        result: Result<ApplyOutcome, String>,
    },
}

/// Диалог исключения узла: добавить маску в `deny` подписки или убрать её.
pub(super) struct ExcludeDialog {
    pub(super) subscription: String,
    pub(super) node: String,
    /// Варианты маски при добавлении; при снятии — одна текущая маска.
    pub(super) choices: Vec<String>,
    pub(super) selected: usize,
    pub(super) remove: bool,
}

/// Диалог, который ждёт свежих настроек демона перед открытием.
enum PendingDialog {
    Exclude(Box<Node>),
    SubMasks { subscription: String },
}

/// Тест скорости, который идёт сейчас.
pub(super) struct SpeedRun {
    /// Что проверяем: id узла или «текущий узел».
    pub(super) target: String,
    pub(super) since: u64,
    pub(super) progress: Option<SpeedtestProgress>,
}

pub(super) struct LogEntry {
    pub(super) at: u64,
    pub(super) tone: Tone,
    pub(super) text: String,
}

pub(super) struct Notice {
    pub(super) text: String,
    pub(super) tone: Tone,
    until: u64,
}

pub(super) struct UpdateRun {
    /// Имя подписки; `None` — обновляются все.
    pub(super) target: Option<String>,
    pub(super) since: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Focus {
    /// Клавиши двигают таблицу.
    #[default]
    Table,
    /// Клавиши прокручивают панель подробностей.
    Details,
}

/// Настройки демона: загружаются при входе на вкладку.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) enum SettingsState {
    /// Ответа ещё нет.
    #[default]
    Loading,
    Ready,
    /// Демон не отдал настройки; текст ошибки показывается на вкладке.
    Failed(String),
}

/// Строка ввода с курсором: текст правится в позиции курсора, а показывается
/// прокрученным так, чтобы курсор оставался в поле.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct LineEdit {
    text: String,
    /// Позиция курсора в символах от начала строки.
    cursor: usize,
}

impl LineEdit {
    pub(super) fn new(text: impl Into<String>) -> Self {
        let text = text.into();
        let cursor = text.chars().count();
        Self { text, cursor }
    }

    pub(super) fn text(&self) -> &str {
        &self.text
    }

    pub(super) fn chars(&self) -> usize {
        self.text.chars().count()
    }

    pub(super) fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
    }

    pub(super) fn push(&mut self, c: char) {
        let at = self.byte_at(self.cursor);
        self.text.insert(at, c);
        self.cursor += 1;
    }

    pub(super) fn backspace(&mut self) {
        if let Some(at) = self.cursor.checked_sub(1) {
            let start = self.byte_at(at);
            let end = self.byte_at(self.cursor);
            self.text.replace_range(start..end, "");
            self.cursor = at;
        }
    }

    pub(super) fn delete(&mut self) {
        if self.cursor < self.chars() {
            let start = self.byte_at(self.cursor);
            let end = self.byte_at(self.cursor + 1);
            self.text.replace_range(start..end, "");
        }
    }

    pub(super) fn home(&mut self) {
        self.cursor = 0;
    }

    pub(super) fn end(&mut self) {
        self.cursor = self.chars();
    }

    pub(super) fn left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub(super) fn right(&mut self) {
        self.cursor = (self.cursor + 1).min(self.chars());
    }

    fn byte_at(&self, index: usize) -> usize {
        self.text
            .char_indices()
            .nth(index)
            .map_or(self.text.len(), |(at, _)| at)
    }

    /// Видимая часть поля шириной `width` вместе с курсором `█`. Курсор всегда
    /// остаётся в поле; у длинного текста виден его конец, а слева стоит «…».
    /// Широкие символы не разрезаются и не выталкивают курсор на нечётной ширине.
    pub(super) fn display(&self, width: usize) -> String {
        let chars: Vec<char> = self.text.chars().collect();
        self.display_chars(&chars, width)
    }

    /// То же, но символы скрыты точками: для ссылки подписки на экране.
    pub(super) fn display_masked(&self, width: usize) -> String {
        let chars: Vec<char> = self.text.chars().map(|_| '•').collect();
        self.display_chars(&chars, width)
    }

    fn display_chars(&self, chars: &[char], width: usize) -> String {
        if width == 0 {
            return String::new();
        }
        if width == 1 {
            return "█".to_owned();
        }
        let cursor = self.cursor.min(chars.len());
        let before_width: usize = chars[..cursor].iter().map(|c| char_width(*c)).sum();
        let (start, ellipsis) = if before_width < width {
            (0, false)
        } else {
            // Оставляем одну ячейку под «…» и одну под курсор; из символов до
            // курсора берём максимальный суффикс, целиком помещающийся в остаток.
            let mut budget = width.saturating_sub(2);
            let mut start = cursor;
            for index in (0..cursor).rev() {
                let cells = char_width(chars[index]);
                if cells > budget {
                    break;
                }
                budget -= cells;
                start = index;
            }
            (start, true)
        };
        let mut out = String::new();
        let mut used = 0;
        if ellipsis {
            out.push('…');
            used = 1;
        }
        for (index, c) in chars.iter().enumerate().skip(start) {
            if index == cursor && used < width {
                out.push('█');
                used += 1;
            }
            let cells = char_width(*c);
            if used + cells > width {
                break;
            }
            out.push(*c);
            used += cells;
        }
        if cursor >= chars.len() && used < width {
            out.push('█');
        }
        out
    }
}

/// Фильтры вкладок: поиск и маски узлов, предупреждения журнала. Сортировка — порядок
/// списка, а не фильтр, поэтому Esc её не сбрасывает.
#[allow(clippy::struct_excessive_bools)]
#[derive(Default)]
pub(super) struct Filters {
    pub(super) text: LineEdit,
    pub(super) subscription: Option<String>,
    /// Мёртвые узлы скрыты; выбранный узел остаётся видимым.
    pub(super) hide_dead: bool,
    /// Исключённые узлы скрыты (`deny` подписки).
    pub(super) hide_excluded: bool,
    /// Маски скрытых узлов (вид TUI); `*` — любая часть имени.
    pub(super) hidden: Vec<String>,
    /// Журнал: только предупреждения и ошибки.
    pub(super) warnings: bool,
    /// Порядок таблицы узлов; сортировка относится к виду списка, как и фильтры.
    pub(super) sort: SortBy,
    pub(super) descending: bool,
}

impl Filters {
    pub(super) fn is_active(&self, tab: Tab) -> bool {
        match tab {
            Tab::Nodes => {
                !self.text.text().trim().is_empty()
                    || self.subscription.is_some()
                    || self.hide_dead
                    || self.hide_excluded
                    || !self.hidden.is_empty()
            }
            Tab::Journal => self.warnings,
            Tab::Overview | Tab::Subscriptions | Tab::Settings => false,
        }
    }

    /// Сбрасывает фильтры вкладки. `true` — очищены маски узлов: их надо сохранить
    /// в настройках вида.
    pub(super) fn clear_all(&mut self, tab: Tab) -> bool {
        match tab {
            Tab::Nodes => {
                let prefs = !self.hidden.is_empty();
                self.text.clear();
                self.subscription = None;
                self.hide_dead = false;
                self.hide_excluded = false;
                self.hidden.clear();
                prefs
            }
            Tab::Journal => {
                self.warnings = false;
                false
            }
            Tab::Overview | Tab::Subscriptions | Tab::Settings => false,
        }
    }

    /// Что сейчас отсекает таблица узлов, одной строкой для заголовка.
    pub(super) fn summary(&self) -> Option<String> {
        let mut parts = Vec::new();
        let search = self.text.text().trim();
        if !search.is_empty() {
            parts.push(format!("поиск: {search}"));
        }
        if let Some(name) = &self.subscription {
            parts.push(format!("подписка: {name}"));
        }
        if self.hide_dead {
            parts.push("мёртвые скрыты".to_owned());
        }
        if self.hide_excluded {
            parts.push("исключённые скрыты".to_owned());
        }
        if !self.hidden.is_empty() {
            parts.push(format!("маски: {}", self.hidden.join(", ")));
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }
}

/// Скорость выбранного узла в битах в секунду: приём и отдача.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Speed {
    pub(super) down: u64,
    pub(super) up: u64,
}

/// Счётчики выбранного узла на прошлом снимке и скорость по ним.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Meter {
    node: String,
    at: Instant,
    uplink: u64,
    downlink: u64,
    speed: Option<Speed>,
}

impl Meter {
    fn start(node: String, at: Instant, uplink: u64, downlink: u64) -> Self {
        Self {
            node,
            at,
            uplink,
            downlink,
            speed: None,
        }
    }

    /// Следующий снимок того же узла. Скорость за прошедший интервал усредняется
    /// с предыдущей пополам.
    fn advance(self, at: Instant, uplink: u64, downlink: u64) -> Self {
        let Some(elapsed) = at.checked_duration_since(self.at) else {
            return self;
        };
        let millis = elapsed.as_millis();
        if millis == 0 {
            return self;
        }
        let rate = Speed {
            down: bits_per_second(downlink.saturating_sub(self.downlink), millis),
            up: bits_per_second(uplink.saturating_sub(self.uplink), millis),
        };
        let speed = match self.speed {
            None => rate,
            Some(old) => Speed {
                down: u64::midpoint(rate.down, old.down),
                up: u64::midpoint(rate.up, old.up),
            },
        };
        Self {
            node: self.node,
            at,
            uplink,
            downlink,
            speed: Some(speed),
        }
    }
}

/// Бит в секунду: `bytes` байт за `millis` миллисекунд.
fn bits_per_second(bytes: u64, millis: u128) -> u64 {
    let bits = u128::from(bytes) * 8_000 / millis;
    u64::try_from(bits).unwrap_or(u64::MAX)
}

/// Порядок двух узлов. Задержку сравнивают только у живых: непроверенные и мёртвые
/// всегда в конце, независимо от направления.
fn order(a: &Node, b: &Node, by: SortBy, descending: bool, names: NameStyle) -> Ordering {
    let ordering = match by {
        SortBy::Priority => return Ordering::Equal,
        SortBy::Latency => return latency_order(a, b, descending),
        SortBy::Name => by_name(a, b, names),
        SortBy::Subscription => a
            .subscription
            .cmp(&b.subscription)
            .then_with(|| by_name(a, b, names)),
        SortBy::Status => status_rank(a.status)
            .cmp(&status_rank(b.status))
            .then_with(|| by_name(a, b, names)),
    };
    if descending {
        ordering.reverse()
    } else {
        ordering
    }
}

fn latency_order(a: &Node, b: &Node, descending: bool) -> Ordering {
    let key = |node: &Node| -> (u8, u64) {
        match node.latency_ms.filter(|_| node.status == NodeStatus::Alive) {
            Some(ms) => (0, ms),
            None => (1, 0),
        }
    };
    let (x, y) = (key(a), key(b));
    if x.0 != y.0 {
        return x.0.cmp(&y.0);
    }
    let ordering = x.1.cmp(&y.1);
    if descending {
        ordering.reverse()
    } else {
        ordering
    }
}

fn by_name(a: &Node, b: &Node, names: NameStyle) -> Ordering {
    display_name(&a.name, names)
        .to_lowercase()
        .cmp(&display_name(&b.name, names).to_lowercase())
}

fn status_rank(status: NodeStatus) -> u8 {
    match status {
        NodeStatus::Alive => 0,
        NodeStatus::Unknown => 1,
        NodeStatus::Dead => 2,
    }
}

/// Маски `deny` по подпискам из ответа демона; ключ без подписки игнорируется.
fn deny_lists(view: &SettingsView) -> Vec<(String, Vec<String>)> {
    view.items
        .iter()
        .filter(|item| item.key == "deny")
        .filter_map(|item| {
            let name = item.subscription.clone()?;
            match &item.value {
                SettingValue::Texts(masks) => Some((name, masks.clone())),
                _ => None,
            }
        })
        .collect()
}

/// Маски всех списков подписок из ответа демона: подписка, список и маски.
fn sub_lists(view: &SettingsView) -> Vec<(String, ListKind, Vec<String>)> {
    view.items
        .iter()
        .filter_map(|item| {
            let name = item.subscription.clone()?;
            let kind = match item.key.as_str() {
                "allow" => ListKind::Allow,
                "deny" => ListKind::Deny,
                "priority" => ListKind::Priority,
                _ => return None,
            };
            match &item.value {
                SettingValue::Texts(masks) => Some((name, kind, masks.clone())),
                _ => None,
            }
        })
        .collect()
}

/// Название вида для подсказок и строк.
pub(super) fn names_label(style: NameStyle) -> &'static str {
    match style {
        NameStyle::Country => "код страны",
        NameStyle::AsIs => "как есть",
    }
}

#[allow(clippy::struct_excessive_bools)]
pub(super) struct App {
    pub(super) now: u64,
    pub(super) link: Link,
    pub(super) status: Option<Status>,
    /// Когда получен `status`: от этого считается время работы демона.
    pub(super) status_at: u64,
    pub(super) nodes: Vec<Node>,
    /// Индексы в `nodes` тех узлов, что прошли фильтр.
    pub(super) visible: Vec<usize>,
    pub(super) filters: Filters,
    pub(super) input: InputMode,
    pub(super) tab: Tab,
    /// Открыта панель подробностей узла или подписки; на широком экране «Узлы» это
    /// отдельный фокус, на узком — окно поверх таблицы.
    pub(super) details: bool,
    /// Какая панель вкладки «Узлы» принимает стрелки: таблица или подробности.
    pub(super) focus: Focus,
    /// Ширина экрана при последней отрисовке вкладки «Узлы»: ниже `NODE_SPLIT` подробности
    /// показаны окном поверх таблицы, и клик мимо закрывает его.
    pub(super) screen_width: usize,
    /// Последние замеры скорости выбранного узла для графика; не больше `SPEED_POINTS`.
    pub(super) speeds: VecDeque<Speed>,
    /// Сколько строк прокручено вниз в подробностях узла (после шапки с кнопками).
    pub(super) details_offset: usize,
    /// Позиция курсора среди видимых узлов.
    pub(super) cursor: usize,
    /// Первая показанная строка таблицы узлов.
    pub(super) offset: usize,
    /// Выбранная строка на вкладке «Подписки».
    pub(super) sub_cursor: usize,
    /// Первая показанная строка списка подписок.
    pub(super) sub_offset: usize,
    /// Сколько строк списка подписок помещается: задаёт отрисовка.
    pub(super) sub_rows: usize,
    /// Сколько строк прокручено в подробностях подписки.
    pub(super) sub_details_offset: usize,
    /// Сколько строк журнала прокручено от конца; 0 — самые свежие.
    pub(super) journal_back: usize,
    /// Сколько строк справки прокручено от начала.
    pub(super) help_offset: usize,
    /// Сколько строк справки помещается: задаёт отрисовка.
    pub(super) help_page: usize,
    pub(super) names: NameStyle,
    /// Выбор палитры из `tui.toml`.
    pub(super) color_mode: ColorMode,
    /// Палитра после выбора и возможностей терминала; по ней рисуется кадр.
    pub(super) color_depth: Colors,
    /// Светлый фон терминала: для ANSI-16 нужна отдельная палитра.
    pub(super) light_background: bool,
    /// Что даёт `auto` в этом терминале: при переключении окружение не переспрашиваем.
    pub(super) color_auto: Colors,
    /// Разрешает ли терминал цвет (`NO_COLOR`, `TERM=dumb` и не-tty уже учтены).
    pub(super) color_allowed: bool,
    /// Маски `deny` подписок, как их отдаёт демон: подписка и её маски.
    pub(super) deny: Vec<(String, Vec<String>)>,
    pub(super) exclude: Option<ExcludeDialog>,
    /// Текст поля правки масок.
    pub(super) mask_edit: LineEdit,
    pub(super) speed: Option<SpeedRun>,
    /// Файл настроек демона, показывается на вкладке «Настройки».
    pub(super) settings_path: String,
    /// Файл вида TUI: у строк «Интерфейса» свой футер.
    pub(super) prefs_path: String,
    /// Настройки демона из `GET /v1/settings`; `None`, пока их не получили.
    pub(super) view: Option<SettingsView>,
    /// Состояние загрузки настроек: ошибка видна на вкладке, `r` повторяет запрос.
    pub(super) settings_state: SettingsState,
    /// Выбранная строка вкладки «Настройки».
    pub(super) setting_cursor: usize,
    /// Первая видимая строка «Настроек».
    pub(super) setting_offset: usize,
    /// Текст поля, которое правят на вкладке «Настройки».
    pub(super) field: LineEdit,
    /// Строка «Настроек», для которой открыто поле правки.
    pub(super) field_row: Option<usize>,
    /// Диалог, ожидающий свежих настроек демона.
    pending_dialog: Option<PendingDialog>,
    /// Терминал меньше минимального размера: работают только q и Ctrl+C.
    pub(super) too_small: bool,
    /// Изменение ждёт подтверждения.
    pub(super) confirm: Option<Confirm>,
    /// Запрос на проверку или сохранение настроек идёт с этой секунды.
    pub(super) saving: Option<u64>,
    /// Ошибка у строки «Настроек»: номер строки и короткий текст.
    pub(super) setting_error: Option<(usize, String)>,
    /// Правка масок выбранной подписки.
    pub(super) sub_edit: Option<SubEdit>,
    /// Форма добавления или изменения подписки.
    pub(super) sub_form: Option<SubForm>,
    /// Маски всех подписок из ответа демона: подписка, список и маски.
    pub(super) sub_lists: Vec<(String, ListKind, Vec<String>)>,
    /// Свои правила маршрутизации для редактора.
    pub(super) rules: Option<RoutingRules>,
    pub(super) rules_error: Option<String>,
    pub(super) rules_loading: bool,
    pub(super) rules_cursor: usize,
    pub(super) rules_offset: usize,
    pub(super) rules_rows: usize,
    /// Форма добавления или изменения правила маршрутизации.
    pub(super) rule_form: Option<RuleForm>,
    /// Какие правила отправлены и ждут ответа.
    pending_rules: Option<RoutingRules>,
    /// Что записать в журнал после успешного сохранения этих правил.
    pending_rules_done: Option<String>,
    /// Куда встанет курсор подписки после подтверждённого сохранения порядка.
    sub_move: Option<usize>,
    /// Куда встанет курсор правила после успешного сохранения порядка.
    rule_move: Option<usize>,
    pub(super) log: VecDeque<LogEntry>,
    pub(super) notice: Option<Notice>,
    pub(super) update: Option<UpdateRun>,
    /// Области нажатий последней отрисовки.
    pub(super) hits: Vec<Hit>,
    pub(super) quit: bool,
    meter: Option<Meter>,
    cursor_id: Option<String>,
    rows: usize,
    last_click: Option<(Target, Instant)>,
}

#[cfg(test)]
impl App {
    /// Экранные координаты первой области нажатия с этой целью: для тестов кликов.
    pub(super) fn hit_at(&self, target: Target) -> Option<(u16, u16)> {
        self.hits
            .iter()
            .find(|hit| hit.target == target)
            .map(|hit| (hit.x, hit.y))
    }
}

fn clip(text: &str) -> String {
    truncate(&sanitize(text), TEXT_WIDTH)
}

/// Клавиши, которые переключают вкладки на обычном экране.
fn switches_tab(code: KeyCode) -> bool {
    matches!(
        code,
        KeyCode::Char('1'..='5') | KeyCode::Tab | KeyCode::BackTab | KeyCode::Left | KeyCode::Right
    )
}

/// Текст ошибки теста скорости в строке состояния. Истёкший срок значит, что сервер проверки
/// не ответил: об этом и подсказка. В журнале остаётся полный текст ошибки.
fn speed_failure(cause: &str) -> String {
    if cause.contains("истёк общий срок запроса") {
        SPEED_TIMEOUT_TEXT.to_owned()
    } else {
        format!("Тест скорости не удался: {cause}")
    }
}

/// Ошибка демона: первая строка — что случилось, вторая — что сделать. Делить надо до
/// очистки: `sanitize` превращает перевод строки в пробел.
fn split_lines(text: &str) -> (&str, Option<&str>) {
    match text.split_once('\n') {
        Some((first, rest)) => (first, Some(rest)),
        None => (text, None),
    }
}

fn one_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" — ")
}

fn saved_message(done: &str, reloaded: &Reloaded) -> (String, Tone) {
    let mut text = done.to_owned();
    let mut tone = Tone::Green;
    if reloaded.xray_restart {
        text.push_str("; xray перезапущен, связь прервалась на несколько секунд");
        tone = Tone::Yellow;
    }
    if !reloaded.restart_required.is_empty() {
        let keys = reloaded.restart_required.join(", ");
        text = format!(
            "{text}; после перезапуска: {keys}. {}",
            render::RESTART_HINT
        );
        tone = Tone::Yellow;
    }
    (text, tone)
}

pub(super) fn rule_items(rule: &RoutingRuleSpec) -> String {
    let mut items = rule.domains.clone();
    items.extend(rule.ips.iter().cloned());
    if items.is_empty() {
        "—".to_owned()
    } else {
        items.join(", ")
    }
}

/// Общие клавиши строки ввода: курсор, Home/End и ввод символа. `true` — клавиша
/// обработана. Символы сверх `max` не принимаются.
fn edit_key(edit: &mut LineEdit, key: &KeyEvent, max: usize) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    match key.code {
        KeyCode::Backspace => edit.backspace(),
        KeyCode::Delete => edit.delete(),
        KeyCode::Left => edit.left(),
        KeyCode::Right => edit.right(),
        KeyCode::Home => edit.home(),
        KeyCode::End => edit.end(),
        KeyCode::Char('u') if ctrl => edit.clear(),
        KeyCode::Char(c) if !ctrl && !alt && !c.is_control() && edit.chars() < max => {
            edit.push(c);
        }
        _ => return false,
    }
    true
}

impl App {
    pub(super) fn new(now: u64) -> Self {
        Self {
            now,
            link: Link::Connecting,
            status: None,
            status_at: now,
            nodes: Vec::new(),
            visible: Vec::new(),
            filters: Filters::default(),
            input: InputMode::Normal,
            tab: Tab::Overview,
            details: false,
            focus: Focus::Table,
            screen_width: 0,
            speeds: VecDeque::new(),
            details_offset: 0,
            cursor: 0,
            offset: 0,
            sub_cursor: 0,
            sub_offset: 0,
            sub_rows: DEFAULT_ROWS,
            sub_details_offset: 0,
            journal_back: 0,
            help_offset: 0,
            help_page: 1,
            names: NameStyle::default(),
            color_mode: ColorMode::default(),
            color_depth: Colors::Ansi256,
            light_background: false,
            color_auto: Colors::Ansi256,
            color_allowed: true,
            deny: Vec::new(),
            exclude: None,
            mask_edit: LineEdit::default(),
            speed: None,
            settings_path: String::new(),
            prefs_path: String::new(),
            view: None,
            settings_state: SettingsState::default(),
            setting_cursor: 0,
            setting_offset: 0,
            field: LineEdit::default(),
            field_row: None,
            pending_dialog: None,
            too_small: false,
            confirm: None,
            saving: None,
            setting_error: None,
            sub_edit: None,
            sub_form: None,
            sub_lists: Vec::new(),
            rules: None,
            rules_error: None,
            rules_loading: false,
            rules_cursor: 0,
            rules_offset: 0,
            rules_rows: 10,
            rule_form: None,
            pending_rules: None,
            pending_rules_done: None,
            sub_move: None,
            rule_move: None,
            log: VecDeque::new(),
            notice: None,
            update: None,
            hits: Vec::new(),
            quit: false,
            meter: None,
            cursor_id: None,
            rows: DEFAULT_ROWS,
            last_click: None,
        }
    }

    /// Скорость выбранного узла; `None`, пока нет двух снимков с его счётчиками.
    pub(super) fn speed(&self) -> Option<Speed> {
        self.meter.as_ref().and_then(|meter| meter.speed)
    }

    pub(super) fn set_now(&mut self, now: u64) {
        self.now = now;
        if self
            .notice
            .as_ref()
            .is_some_and(|notice| notice.until <= now)
        {
            self.notice = None;
        }
    }

    /// Сколько строк таблицы помещается на экране; задаёт отрисовка.
    pub(super) fn set_rows(&mut self, rows: usize) {
        self.rows = rows.max(1);
        self.scroll_to_cursor();
    }

    pub(super) fn current(&self) -> Option<&Node> {
        self.visible
            .get(self.cursor)
            .and_then(|index| self.nodes.get(*index))
    }

    pub(super) fn subscription_names(&self) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        let from_status = self
            .status
            .iter()
            .flat_map(|status| status.subscriptions.iter().map(|sub| &sub.name));
        let from_nodes = self.nodes.iter().map(|node| &node.subscription);
        for name in from_status.chain(from_nodes) {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
        names
    }

    /// Записи журнала, которые показывает вкладка: все или только предупреждения и ошибки.
    pub(super) fn journal_entries(&self) -> Vec<&LogEntry> {
        self.log
            .iter()
            .filter(|entry| {
                !self.filters.warnings || matches!(entry.tone, Tone::Yellow | Tone::Red)
            })
            .collect()
    }

    /// Есть ли у демона хоть одна подписка. До первого `status` это неизвестно:
    /// онбординг «подписок нет» показывается только по полученному пустому списку.
    pub(super) fn no_subscriptions(&self) -> bool {
        self.status
            .as_ref()
            .is_some_and(|status| status.subscriptions.is_empty())
    }

    pub(super) fn handle_key(&mut self, key: KeyEvent) -> Option<Effect> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.quit = true;
            return None;
        }
        if self.too_small {
            if key.code == KeyCode::Char('q')
                && !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            {
                self.quit = true;
            }
            return None;
        }
        // Ошибка держится дольше обычных сообщений, но любая клавиша, кроме переключения
        // вкладок, убирает её раньше срока.
        if self.input != InputMode::Normal || !switches_tab(key.code) {
            self.clear_error_notice();
        }
        if self.exclude.is_some() {
            return self.exclude_key(key);
        }
        if self.confirm.is_some() {
            return self.confirm_key(key);
        }
        match self.input {
            InputMode::Help => {
                self.help_key(key);
                None
            }
            InputMode::Filter => self.filter_key(key),
            InputMode::Masks => self.masks_key(key),
            InputMode::Field => self.field_key(key),
            InputMode::SubMasks => self.sub_masks_key(key),
            InputMode::SubForm => self.sub_form_key(key),
            InputMode::Rules => self.rules_key(key),
            InputMode::RuleForm => self.rule_form_key(key),
            InputMode::Normal => self.normal_key(key),
        }
    }

    pub(super) fn handle_mouse(&mut self, mouse: MouseEvent, at: Instant) -> Option<Effect> {
        if self.too_small {
            return None;
        }
        match mouse.kind {
            MouseEventKind::ScrollUp => self.wheel(true),
            MouseEventKind::ScrollDown => self.wheel(false),
            MouseEventKind::Down(MouseButton::Left) => {
                return self.press(mouse.column, mouse.row, at);
            }
            _ => {}
        }
        None
    }

    /// Колесо мыши: в справке листает её, в модалках и полях ввода ничего не делает,
    /// иначе прокручивает текущую вкладку.
    fn wheel(&mut self, up: bool) {
        if self.confirm.is_some() || self.exclude.is_some() {
            return;
        }
        match self.input {
            InputMode::Help => {
                if up {
                    self.help_offset = self.help_offset.saturating_sub(WHEEL_ROWS);
                } else {
                    self.help_offset = self.help_offset.saturating_add(WHEEL_ROWS);
                }
            }
            InputMode::Normal => {
                if up {
                    self.scroll_up(WHEEL_ROWS);
                } else {
                    self.scroll_down(WHEEL_ROWS);
                }
            }
            InputMode::Filter
            | InputMode::Masks
            | InputMode::Field
            | InputMode::SubMasks
            | InputMode::SubForm
            | InputMode::Rules
            | InputMode::RuleForm => {}
        }
    }

    fn press(&mut self, column: u16, row: u16, at: Instant) -> Option<Effect> {
        if self.input == InputMode::Help {
            self.input = InputMode::Normal;
            return None;
        }
        let Some(target) = self
            .hits
            .iter()
            .find(|hit| hit.contains(column, row))
            .map(|hit| hit.target)
        else {
            self.dismiss();
            return None;
        };
        // Пока ждут ответа на вопрос, нажатия мимо кнопок ничего не делают.
        if self.confirm.is_some() && !matches!(target, Target::ConfirmYes | Target::ConfirmNo) {
            return None;
        }
        // Плашка окна нажимает клавишу в нём и не сбрасывает поле до ответа на неё.
        if !matches!(target, Target::Key(_))
            && matches!(
                self.input,
                InputMode::Filter | InputMode::Masks | InputMode::Field | InputMode::SubMasks
            )
        {
            if self.input == InputMode::Field {
                self.field_row = None;
            }
            self.input = InputMode::Normal;
            self.sub_edit = None;
        }
        self.click(target, at)
    }

    /// Щелчок мимо окна закрывает его, как Esc. Без открытого окна ничего не делает.
    fn dismiss(&mut self) {
        if self.confirm.is_some() {
            self.cancel_confirm();
        } else if self.exclude.is_some() {
            self.exclude = None;
        } else if self.sub_form.is_some() {
            self.close_sub_form();
        } else if self.rule_form.is_some() {
            self.close_rule_form();
        } else if matches!(self.input, InputMode::Rules | InputMode::Masks) {
            self.input = InputMode::Normal;
        } else if self.sub_edit.is_some() {
            self.close_sub_edit();
        } else if self.details && (self.tab != Tab::Nodes || self.screen_width < NODE_SPLIT) {
            self.details = false;
            self.sub_details_offset = 0;
        }
    }

    fn click(&mut self, target: Target, at: Instant) -> Option<Effect> {
        let double = self.last_click.is_some_and(|(previous, when)| {
            previous == target && at.duration_since(when) <= DOUBLE_CLICK
        });
        self.last_click = Some((target, at));
        match target {
            Target::Tab(tab) => return self.switch(tab),
            Target::NodeRow(index) => {
                self.focus = Focus::Table;
                self.move_to(index);
                if double {
                    return self.pin_current();
                }
            }
            Target::SubRow(index) => {
                self.sub_cursor = index.min(self.subscription_count().saturating_sub(1));
                self.sub_details_offset = 0;
            }
            Target::Pin => return self.pin_current(),
            Target::Autoselect => return self.unpin(),
            Target::DeadToggle => self.toggle_dead(),
            Target::SubFilter => self.next_subscription(),
            Target::Search => self.input = InputMode::Filter,
            Target::ExcludedToggle => self.toggle_excluded(),
            Target::Sort(by) => self.sort_click(by),
            Target::HiddenEdit => self.start_masks(),
            Target::SpeedNode => return self.speed_selected(),
            Target::SettingRow(index) => self.select_setting(index),
            Target::SettingCell(index) => {
                self.select_setting(index);
                return self.activate(index);
            }
            Target::SettingLevel(level) => return self.choose_level(level),
            Target::ConfirmYes => return self.confirm_yes(),
            Target::ConfirmNo => self.cancel_confirm(),
            Target::Key(code) => return self.handle_key(KeyEvent::new(code, KeyModifiers::NONE)),
        }
        None
    }

    fn normal_key(&mut self, key: KeyEvent) -> Option<Effect> {
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return None;
        }
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Esc => return self.escape(),
            KeyCode::Char('1') => return self.switch(Tab::Overview),
            KeyCode::Char('2') => return self.switch(Tab::Nodes),
            KeyCode::Char('3') => return self.switch(Tab::Subscriptions),
            KeyCode::Char('4') => return self.switch(Tab::Journal),
            KeyCode::Char('5') => return self.switch(Tab::Settings),
            KeyCode::Tab | KeyCode::BackTab
                if self.tab == Tab::Nodes && self.screen_width >= NODE_SPLIT =>
            {
                self.focus = match self.focus {
                    Focus::Table => Focus::Details,
                    Focus::Details => Focus::Table,
                };
            }
            KeyCode::Tab | KeyCode::Right => return self.step_tab(true),
            KeyCode::BackTab | KeyCode::Left => return self.step_tab(false),
            KeyCode::Char('m') if self.tab == Tab::Subscriptions => {
                return self.start_sub_edit();
            }
            KeyCode::Char('n') if self.tab == Tab::Subscriptions => return self.start_sub_add(),
            KeyCode::Char('e') if self.tab == Tab::Subscriptions => {
                return self.start_sub_edit_form();
            }
            KeyCode::Char('d') if self.tab == Tab::Subscriptions => return self.start_sub_delete(),
            KeyCode::Char('[') if self.tab == Tab::Subscriptions => return self.move_sub(true),
            KeyCode::Char(']') if self.tab == Tab::Subscriptions => return self.move_sub(false),
            KeyCode::Up | KeyCode::Char('k') => self.scroll_up(1),
            KeyCode::Down | KeyCode::Char('j') => self.scroll_down(1),
            KeyCode::PageUp => self.scroll_up(self.page()),
            KeyCode::PageDown => self.scroll_down(self.page()),
            KeyCode::Home | KeyCode::Char('g') => self.jump(false),
            KeyCode::End | KeyCode::Char('G') => self.jump(true),
            KeyCode::Char('/') if self.tab == Tab::Nodes => self.input = InputMode::Filter,
            KeyCode::Char('?') | KeyCode::F(1) => {
                self.help_offset = 0;
                self.input = InputMode::Help;
            }
            KeyCode::Enter => return self.enter(),
            KeyCode::Char('p') if self.tab == Tab::Nodes => return self.pin_current(),
            KeyCode::Char('a') => return self.unpin(),
            KeyCode::Char('u') => return self.update_key(),
            KeyCode::Char('d') if self.tab == Tab::Nodes => self.toggle_dead(),
            KeyCode::Char('s') if self.tab == Tab::Nodes => self.next_subscription(),
            KeyCode::Char('w') if self.tab == Tab::Journal => {
                self.filters.warnings = !self.filters.warnings;
            }
            KeyCode::Char('r') if self.tab == Tab::Settings => return Some(self.retry_settings()),
            KeyCode::Char('o') if self.tab == Tab::Nodes => self.cycle_sort(),
            KeyCode::Char('x') if self.tab == Tab::Nodes => return self.start_exclude(),
            KeyCode::Char('e') if self.tab == Tab::Nodes => self.toggle_excluded(),
            KeyCode::Char('h') if self.tab == Tab::Nodes => self.start_masks(),
            KeyCode::Char('t') if self.tab == Tab::Nodes => return self.speed_selected(),
            KeyCode::Char('s') if self.tab == Tab::Overview => return self.speedtest(None),
            KeyCode::Char(' ') if self.tab == Tab::Settings => {
                return self.activate(self.setting_cursor);
            }
            _ => {}
        }
        None
    }

    fn help_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Up => self.help_offset = self.help_offset.saturating_sub(1),
            KeyCode::Down => self.help_offset = self.help_offset.saturating_add(1),
            KeyCode::PageUp => self.help_offset = self.help_offset.saturating_sub(self.help_page),
            KeyCode::PageDown => {
                self.help_offset = self.help_offset.saturating_add(self.help_page);
            }
            KeyCode::Home => self.help_offset = 0,
            KeyCode::End => self.help_offset = usize::MAX,
            _ => self.input = InputMode::Normal,
        }
    }

    fn field_key(&mut self, key: KeyEvent) -> Option<Effect> {
        match key.code {
            KeyCode::Esc => {
                self.field_row = None;
                self.input = InputMode::Normal;
            }
            KeyCode::Enter => return self.commit_field(),
            _ => {
                edit_key(&mut self.field, &key, FILTER_MAX);
            }
        }
        None
    }

    fn masks_key(&mut self, key: KeyEvent) -> Option<Effect> {
        match key.code {
            KeyCode::Esc => self.input = InputMode::Normal,
            KeyCode::Enter => {
                self.input = InputMode::Normal;
                self.filters.hidden = split_masks(self.mask_edit.text());
                self.mask_edit.clear();
                self.refilter();
                let text = if self.filters.hidden.is_empty() {
                    "Скрытых узлов нет".to_owned()
                } else {
                    format!("Скрыто масками: {}", self.filters.hidden.join(", "))
                };
                self.notify(Tone::Green, &text, NOTICE_SECS);
                return Some(Effect::SavePrefs(self.prefs()));
            }
            _ => {
                edit_key(&mut self.mask_edit, &key, FILTER_MAX);
            }
        }
        None
    }

    fn filter_key(&mut self, key: KeyEvent) -> Option<Effect> {
        match key.code {
            KeyCode::Esc => {
                self.input = InputMode::Normal;
                return self.clear_filters();
            }
            KeyCode::Enter => self.input = InputMode::Normal,
            KeyCode::Up => self.move_up(1),
            KeyCode::Down => self.move_down(1),
            KeyCode::PageUp => self.move_up(self.page()),
            KeyCode::PageDown => self.move_down(self.page()),
            _ => {
                if edit_key(&mut self.filters.text, &key, FILTER_MAX) {
                    self.refilter();
                }
            }
        }
        None
    }

    /// Применяет ответ. Если после ответа нужен ещё один запрос к демону, возвращает его.
    pub(super) fn apply(&mut self, msg: Msg) -> Option<Effect> {
        match msg {
            Msg::Connected => {
                self.link = Link::Up;
                return Some(self.reload_settings());
            }
            Msg::Snapshot(snapshot) => self.set_snapshot(*snapshot),
            Msg::Event(event) => {
                let (tone, text) = render::journal_text(&event, self.names);
                self.push_log(tone, &text);
            }
            Msg::Down { reason, retry_in } => self.on_down(&reason, retry_in),
            Msg::Pinned(result) => self.on_pinned(result),
            Msg::Updated(result) => self.on_updated(result),
            Msg::SpeedProgress(progress) => {
                if let Some(run) = self.speed.as_mut() {
                    run.progress = progress;
                }
            }
            Msg::SpeedDone(result) => self.on_speed(result),
            Msg::Settings(result) => self.on_settings(result),
            Msg::Subscription(result) => self.on_subscription(result),
            Msg::RoutingRules(result) => self.on_routing_rules(result),
            Msg::RoutingDone(result) => self.on_routing_done(result),
            Msg::Checked { edit, result } => return self.on_checked(edit, result),
            Msg::Applied { edit, result } => self.on_applied(&edit, result),
            Msg::Saved(Ok(())) => {}
            Msg::Saved(Err(error)) => {
                let (cause, _) = split_lines(&error);
                self.fail(&format!("Не удалось сохранить вид: {cause}"));
            }
        }
        None
    }

    fn set_snapshot(&mut self, snapshot: Snapshot) {
        self.link = Link::Up;
        self.status = Some(snapshot.status);
        self.status_at = self.now;
        self.nodes = snapshot.nodes.nodes;
        self.measure(snapshot.at);
        if let Some(speed) = self.speed() {
            self.push_speed(speed);
        }
        self.refilter();
    }

    /// Добавляет замер в график; самый старый уходит, когда буфер полон.
    fn push_speed(&mut self, speed: Speed) {
        if self.speeds.len() >= SPEED_POINTS {
            self.speeds.pop_front();
        }
        self.speeds.push_back(speed);
    }

    /// Смена узла и уменьшение счётчика (перезапуск xray) начинают измерение заново.
    fn measure(&mut self, at: Instant) {
        let reading = self
            .nodes
            .iter()
            .find(|node| node.selected)
            .and_then(|node| Some((node.id.clone(), node.uplink_bytes?, node.downlink_bytes?)));
        self.meter = match (reading, self.meter.take()) {
            (None, _) => None,
            (Some((node, uplink, downlink)), Some(meter))
                if meter.node == node && uplink >= meter.uplink && downlink >= meter.downlink =>
            {
                Some(meter.advance(at, uplink, downlink))
            }
            (Some((node, uplink, downlink)), _) => {
                // Другой узел или перезапуск счётчиков: прошлые замеры к нему не относятся.
                self.speeds.clear();
                Some(Meter::start(node, at, uplink, downlink))
            }
        };
    }

    fn on_down(&mut self, reason: &str, retry_in: Duration) {
        // После обрыва интервал до следующего снимка не говорит о скорости.
        self.meter = None;
        self.speeds.clear();
        let (cause, hint) = split_lines(reason);
        let cause = clip(cause);
        if !matches!(self.link, Link::Down { .. }) {
            self.push_log(Tone::Red, &format!("демон недоступен: {cause}"));
        }
        self.link = Link::Down {
            reason: cause,
            hint: hint.map(clip).filter(|hint| !hint.trim().is_empty()),
            retry_at: self.now + retry_in.as_secs(),
        };
    }

    fn on_pinned(&mut self, result: Result<Pinned, String>) {
        match result {
            Ok(Pinned { node: Some(id) }) => {
                let dead = self
                    .nodes
                    .iter()
                    .any(|node| node.id == id && node.status == NodeStatus::Dead);
                if dead {
                    let text = format!("Узел «{id}» закреплён, но сейчас не отвечает");
                    self.notify(Tone::Yellow, &text, NOTICE_SECS);
                } else {
                    let text = format!("Узел «{id}» закреплён");
                    self.notify(Tone::Green, &text, NOTICE_SECS);
                }
            }
            Ok(Pinned { node: None }) => self.notify(
                Tone::Green,
                "Закрепление снято: узел выбирается автоматически",
                NOTICE_SECS,
            ),
            Err(error) => {
                let (cause, _) = split_lines(&error);
                self.fail(&format!("Не удалось изменить закрепление: {cause}"));
            }
        }
    }

    fn on_updated(&mut self, result: Result<Updates, String>) {
        self.update = None;
        match result {
            Ok(updates) if updates.results.is_empty() => {
                self.notify(Tone::Yellow, "Подписок для обновления нет", NOTICE_SECS);
            }
            Ok(updates) => {
                let tone = if render::failed(&updates) > 0 {
                    Tone::Red
                } else {
                    Tone::Green
                };
                let lines = render::updates(Term::new(false, None), &updates);
                let text = format!("Обновление завершено: {}", lines.replace('\n', "; "));
                self.notify(tone, &text, RESULT_SECS);
            }
            Err(error) => {
                let (cause, _) = split_lines(&error);
                self.fail(&format!("Не удалось обновить подписки: {cause}"));
            }
        }
    }

    fn fail(&mut self, text: &str) {
        self.push_log(Tone::Red, text);
        self.notify(Tone::Red, text, RESULT_SECS);
    }

    fn notify(&mut self, tone: Tone, text: &str, secs: u64) {
        self.notice = Some(Notice {
            text: clip(text),
            tone,
            until: self.now + secs,
        });
    }

    /// Предупреждение при запуске, например о повреждённом `tui.toml`.
    pub(super) fn startup_warning(&mut self, text: &str) {
        self.push_log(Tone::Yellow, text);
        self.notify(Tone::Yellow, text, RESULT_SECS);
    }

    fn clear_error_notice(&mut self) {
        if self
            .notice
            .as_ref()
            .is_some_and(|notice| notice.tone == Tone::Red)
        {
            self.notice = None;
        }
    }

    fn push_log(&mut self, tone: Tone, text: &str) {
        if self.log.len() >= LOG_CAP {
            self.log.pop_front();
        }
        self.log.push_back(LogEntry {
            at: self.now,
            tone,
            text: clip(text),
        });
    }

    fn pin_current(&mut self) -> Option<Effect> {
        if self.saving_blocked() {
            return None;
        }
        match self.current().map(|node| (node.id.clone(), node.excluded)) {
            Some((_, true)) => self.notify(
                Tone::Yellow,
                "Исключённый узел не закрепить: сначала снимите исключение клавишей x",
                NOTICE_SECS,
            ),
            Some((id, false)) => return Some(Effect::Pin(id)),
            None => self.notify(
                Tone::Yellow,
                "Нет узла, который можно закрепить",
                NOTICE_SECS,
            ),
        }
        None
    }

    fn unpin(&mut self) -> Option<Effect> {
        if self.saving_blocked() {
            return None;
        }
        // Без статуса не знаем, закреплён ли узел: спрашиваем демон.
        let automatic = self
            .status
            .as_ref()
            .is_some_and(|status| !status.node.as_ref().is_some_and(|node| node.pinned));
        if !automatic {
            return Some(Effect::Unpin);
        }
        self.notify(
            Tone::Yellow,
            "Узел и так выбирается автоматически",
            NOTICE_SECS,
        );
        None
    }

    /// На вкладке «Подписки» — выбранная подписка, в остальных местах — все.
    fn update_key(&mut self) -> Option<Effect> {
        if self.tab == Tab::Subscriptions {
            return self.update_selected();
        }
        self.start_update(None)
    }

    fn update_selected(&mut self) -> Option<Effect> {
        let Some(name) = self.subscription_names().get(self.sub_cursor).cloned() else {
            self.notify(Tone::Yellow, "Нет подписки для обновления", NOTICE_SECS);
            return None;
        };
        self.start_update(Some(name))
    }

    fn start_update(&mut self, target: Option<String>) -> Option<Effect> {
        if self.saving_blocked() {
            return None;
        }
        if self.update.is_some() {
            self.notify(Tone::Yellow, "Обновление уже идёт", NOTICE_SECS);
            return None;
        }
        self.notice = None;
        self.update = Some(UpdateRun {
            target: target.clone(),
            since: self.now,
        });
        Some(Effect::Update(target))
    }

    fn toggle_names(&mut self) -> Effect {
        self.names = match self.names {
            NameStyle::Country => NameStyle::AsIs,
            NameStyle::AsIs => NameStyle::Country,
        };
        self.refilter();
        let text = format!("Значки в именах: {}", names_label(self.names));
        self.notify(Tone::Green, &text, NOTICE_SECS);
        Effect::SavePrefs(self.prefs())
    }

    fn cycle_colors(&mut self) -> Effect {
        self.color_mode = self.color_mode.next();
        self.color_depth = match self.color_mode {
            ColorMode::Auto => self.color_auto,
            ColorMode::Ansi16 => Colors::Ansi16,
            ColorMode::Ansi256 => Colors::Ansi256,
            ColorMode::None => Colors::None,
        };
        if !self.color_allowed {
            self.color_depth = Colors::None;
        }
        let text = format!("Цвета: {}", self.color_mode.label());
        self.notify(Tone::Green, &text, NOTICE_SECS);
        Effect::SavePrefs(self.prefs())
    }

    fn prefs(&self) -> Prefs {
        Prefs {
            names: self.names,
            hidden: self.filters.hidden.clone(),
            colors: self.color_mode,
        }
    }

    /// Щелчок по заголовку: тот же столбец меняет направление, другой — выбирает порядок.
    fn sort_click(&mut self, by: SortBy) {
        if self.filters.sort == by {
            self.filters.descending = !self.filters.descending;
        } else {
            self.filters.sort = by;
            self.filters.descending = false;
        }
        self.refilter();
    }

    fn cycle_sort(&mut self) {
        self.filters.sort = self.filters.sort.next();
        self.filters.descending = false;
        self.refilter();
        let text = format!("Сортировка: {}", self.filters.sort.label());
        self.notify(Tone::Green, &text, NOTICE_SECS);
    }

    fn start_masks(&mut self) {
        if self.tab == Tab::Nodes {
            self.mask_edit = LineEdit::new(self.filters.hidden.join(", "));
            self.input = InputMode::Masks;
        }
    }

    fn speed_selected(&mut self) -> Option<Effect> {
        let Some(id) = self.current().map(|node| node.id.clone()) else {
            self.notify(Tone::Yellow, "Нет узла для теста скорости", NOTICE_SECS);
            return None;
        };
        self.speedtest(Some(id))
    }

    /// Запускает тест скорости, если другой не идёт. `None` — через текущий узел.
    fn speedtest(&mut self, node: Option<String>) -> Option<Effect> {
        if self.saving_blocked() {
            return None;
        }
        if self.speed.is_some() {
            self.notify(Tone::Yellow, "Тест скорости уже идёт", NOTICE_SECS);
            return None;
        }
        self.notice = None;
        let target = node.clone().unwrap_or_else(|| "текущий узел".to_owned());
        self.speed = Some(SpeedRun {
            target,
            since: self.now,
            progress: None,
        });
        Some(Effect::SpeedTest(node))
    }

    fn on_speed(&mut self, result: Result<SpeedtestResult, String>) {
        if self.speed.take().is_none() {
            return;
        }
        match result {
            Ok(result) => {
                let best = result
                    .runs
                    .iter()
                    .map(|run| run.mbps)
                    .fold(0.0_f64, f64::max);
                let latency = result.runs.first().map(|run| run.ttfb_ms);
                let text = format!(
                    "Тест скорости «{}»: ↓ {best:.1} Мбит/с, задержка {}",
                    result.node,
                    render::latency_text(latency)
                );
                self.push_log(Tone::Green, &text);
                self.notify(Tone::Green, &text, RESULT_SECS);
            }
            Err(error) => {
                let (cause, _) = split_lines(&error);
                self.push_log(Tone::Red, &format!("Тест скорости не удался: {cause}"));
                self.notify(Tone::Red, &speed_failure(cause), RESULT_SECS);
            }
        }
    }

    fn toggle_dead(&mut self) {
        if self.tab == Tab::Nodes {
            self.filters.hide_dead = !self.filters.hide_dead;
            self.refilter();
        }
    }

    fn next_subscription(&mut self) {
        let names = self.subscription_names();
        if names.is_empty() {
            return;
        }
        let current = self
            .filters
            .subscription
            .as_ref()
            .and_then(|name| names.iter().position(|candidate| candidate == name))
            .map_or(0, |index| index + 1);
        let next = (current + 1) % (names.len() + 1);
        self.filters.subscription = next
            .checked_sub(1)
            .and_then(|index| names.get(index))
            .cloned();
        self.refilter();
    }

    /// Сбрасывает все фильтры вкладки. Если очищены маски узлов, их надо сохранить
    /// в настройках вида.
    fn clear_filters(&mut self) -> Option<Effect> {
        if !self.filters.is_active(self.tab) {
            return None;
        }
        let save = self.filters.clear_all(self.tab);
        self.refilter();
        self.notify(Tone::Green, "Фильтры сброшены", NOTICE_SECS);
        save.then(|| Effect::SavePrefs(self.prefs()))
    }

    /// Esc: сначала фильтры вкладки, потом подробности, на верхнем уровне — выход.
    /// Тест скорости отменяется первым: запрос к демону прерывается.
    fn escape(&mut self) -> Option<Effect> {
        if self.speed.take().is_some() {
            self.notify(Tone::Yellow, "Тест скорости отменён", NOTICE_SECS);
            return Some(Effect::CancelSpeedTest);
        }
        if self.filters.is_active(self.tab) {
            return self.clear_filters();
        }
        if self.details {
            self.details = false;
            self.sub_details_offset = 0;
            self.focus = Focus::Table;
        } else if self.tab == Tab::Nodes && self.focus == Focus::Details {
            self.focus = Focus::Table;
        } else {
            self.quit = true;
        }
        None
    }

    fn enter(&mut self) -> Option<Effect> {
        match self.tab {
            Tab::Nodes => {
                if self.current().is_none() {
                    self.notify(Tone::Yellow, "Нет узла для подробностей", NOTICE_SECS);
                } else if self.screen_width >= NODE_SPLIT {
                    self.focus = match self.focus {
                        Focus::Table => Focus::Details,
                        Focus::Details => Focus::Table,
                    };
                } else {
                    self.details = !self.details;
                    self.focus = if self.details {
                        Focus::Details
                    } else {
                        Focus::Table
                    };
                }
            }
            Tab::Subscriptions => {
                if self.details {
                    self.details = false;
                    self.sub_details_offset = 0;
                } else {
                    self.details = true;
                }
            }
            Tab::Settings => return self.activate(self.setting_cursor),
            Tab::Overview | Tab::Journal => {}
        }
        None
    }

    /// Переход на вкладку. Вход на «Настройки» перечитывает их: файл мог поменяться руками.
    fn switch(&mut self, tab: Tab) -> Option<Effect> {
        let entering = self.tab != tab;
        if entering {
            self.details = false;
            self.focus = Focus::Table;
            self.sub_details_offset = 0;
        }
        self.tab = tab;
        if entering && tab == Tab::Settings {
            return Some(self.reload_settings());
        }
        None
    }

    fn step_tab(&mut self, forward: bool) -> Option<Effect> {
        let count = Tab::ALL.len();
        let index = Tab::ALL
            .iter()
            .position(|tab| *tab == self.tab)
            .unwrap_or(0);
        let next = if forward {
            (index + 1) % count
        } else {
            (index + count - 1) % count
        };
        Tab::ALL.get(next).and_then(|tab| self.switch(*tab))
    }

    fn scroll_up(&mut self, by: usize) {
        match self.tab {
            Tab::Nodes if self.details_focused() => {
                self.details_offset = self.details_offset.saturating_sub(by);
            }
            Tab::Nodes => self.move_up(by),
            Tab::Subscriptions if self.details => {
                self.sub_details_offset = self.sub_details_offset.saturating_sub(by);
            }
            Tab::Subscriptions => {
                self.sub_cursor = self.sub_cursor.saturating_sub(by);
                self.keep_sub_visible(self.sub_rows);
            }
            Tab::Journal => self.journal_back = self.journal_back.saturating_add(by),
            Tab::Settings => self.select_setting(self.setting_cursor.saturating_sub(by)),
            Tab::Overview => {}
        }
    }

    fn scroll_down(&mut self, by: usize) {
        match self.tab {
            Tab::Nodes if self.details_focused() => {
                self.details_offset = self.details_offset.saturating_add(by);
            }
            Tab::Nodes => self.move_down(by),
            Tab::Subscriptions if self.details => {
                self.sub_details_offset = self.sub_details_offset.saturating_add(by);
            }
            Tab::Subscriptions => {
                self.sub_cursor = self
                    .sub_cursor
                    .saturating_add(by)
                    .min(self.subscription_count().saturating_sub(1));
                self.keep_sub_visible(self.sub_rows);
            }
            Tab::Journal => self.journal_back = self.journal_back.saturating_sub(by),
            Tab::Settings => self.select_setting(self.setting_cursor.saturating_add(by)),
            Tab::Overview => {}
        }
    }

    /// Home и End: в начало или в конец списка текущей вкладки.
    fn jump(&mut self, end: bool) {
        match self.tab {
            Tab::Nodes if self.details_focused() => {
                self.details_offset = if end { usize::MAX } else { 0 };
            }
            Tab::Nodes => self.move_to(if end { usize::MAX } else { 0 }),
            Tab::Subscriptions if self.details => {
                self.sub_details_offset = if end { usize::MAX } else { 0 };
            }
            Tab::Subscriptions => {
                let last = self.subscription_count().saturating_sub(1);
                self.sub_cursor = if end { last } else { 0 };
                self.keep_sub_visible(self.sub_rows);
            }
            Tab::Journal => self.journal_back = if end { 0 } else { usize::MAX },
            Tab::Settings => self.select_setting(if end { usize::MAX } else { 0 }),
            Tab::Overview => {}
        }
    }

    /// Прокручиваются ли сейчас подробности узла: окно на узком экране или фокус
    /// на панели справа.
    fn details_focused(&self) -> bool {
        self.details || (self.focus == Focus::Details && self.screen_width >= NODE_SPLIT)
    }

    /// Маска `deny` подписки, которая исключает узел; `None`, если узел в автовыборе.
    fn excluding_mask(&self, node: &Node) -> Option<String> {
        self.deny
            .iter()
            .filter(|(name, _)| *name == node.subscription)
            .flat_map(|(_, masks)| masks.iter())
            .find(|mask| Pattern::new(mask).matches(&node.name))
            .cloned()
    }

    fn deny_of(&self, subscription: &str) -> Vec<String> {
        self.deny
            .iter()
            .find(|(name, _)| name.as_str() == subscription)
            .map(|(_, masks)| masks.clone())
            .unwrap_or_default()
    }

    /// Сколько узлов подписки задевает маска.
    pub(super) fn affected(&self, subscription: &str, mask: &str) -> usize {
        let pattern = Pattern::new(mask);
        self.nodes
            .iter()
            .filter(|node| node.subscription == subscription && pattern.matches(&node.name))
            .count()
    }

    /// `x`: исключить узел из автовыбора или снять исключение, если он уже исключён.
    /// Перед диалогом перечитываем настройки, чтобы не отправить устаревший список масок.
    fn start_exclude(&mut self) -> Option<Effect> {
        if self.saving_blocked() {
            return None;
        }
        let Some(node) = self.current().cloned() else {
            self.notify(Tone::Yellow, "Нет узла для исключения", NOTICE_SECS);
            return None;
        };
        self.request_settings_for(PendingDialog::Exclude(Box::new(node)))
    }

    /// Открывает диалог исключения по уже свежим настройкам демона.
    fn open_exclude_dialog(&mut self, node: &Node) {
        let remove = self.excluding_mask(node);
        if node.excluded && remove.is_none() {
            self.notify(
                Tone::Yellow,
                "Маска исключения не найдена: откройте «Подписки» (3), клавиша m, и проверьте deny",
                NOTICE_SECS,
            );
            return;
        }
        let choices = if let Some(mask) = &remove {
            vec![mask.clone()]
        } else {
            let mut choices = vec![escape_literal(&node.name)];
            let label = display_name(&node.name, NameStyle::Country);
            let word = without_code(&label)
                .split_whitespace()
                .next()
                .unwrap_or_default();
            let suggested = format!("{}*", escape_literal(word));
            if !word.is_empty() && !choices.contains(&suggested) {
                choices.push(suggested);
            }
            choices
        };
        self.exclude = Some(ExcludeDialog {
            subscription: node.subscription.clone(),
            node: node.id.clone(),
            choices,
            selected: 0,
            remove: remove.is_some(),
        });
    }

    /// Загружены ли настройки демона и готовы ли они для правки масок.
    fn settings_ready(&self) -> bool {
        self.view.is_some() && self.settings_state == SettingsState::Ready
    }

    /// Начать перечитывание настроек: форма показывает индикатор загрузки, а правки
    /// масел ждут ответа `Ready`.
    fn reload_settings(&mut self) -> Effect {
        self.settings_state = SettingsState::Loading;
        Effect::LoadSettings
    }

    /// Запоминает диалог и просит свежие настройки; откроется он после ответа `Ready`.
    fn request_settings_for(&mut self, dialog: PendingDialog) -> Option<Effect> {
        if self.pending_dialog.is_some() {
            self.notify(Tone::Yellow, "Настройки уже загружаются", NOTICE_SECS);
            return None;
        }
        self.pending_dialog = Some(dialog);
        Some(self.reload_settings())
    }

    fn exclude_key(&mut self, key: KeyEvent) -> Option<Effect> {
        let dialog = self.exclude.as_mut()?;
        let count = dialog.choices.len();
        match key.code {
            KeyCode::Esc => self.exclude = None,
            KeyCode::Left | KeyCode::Up | KeyCode::BackTab => {
                dialog.selected = (dialog.selected + count - 1) % count;
            }
            KeyCode::Right | KeyCode::Down | KeyCode::Tab => {
                dialog.selected = (dialog.selected + 1) % count;
            }
            KeyCode::Char('1') if count >= 1 => dialog.selected = 0,
            KeyCode::Char('2') if count >= 2 => dialog.selected = 1,
            KeyCode::Enter => return self.confirm_exclude(),
            _ => {}
        }
        None
    }

    /// Исключение или возврат узла: маска `deny` подписки. Сначала проверка, потом, если
    /// понадобится, вопрос про перезапуск xray.
    fn confirm_exclude(&mut self) -> Option<Effect> {
        if self.saving_blocked() {
            return None;
        }
        if !self.settings_ready() {
            let text = "Настройки ещё не загружены: обновляю";
            self.notify(Tone::Yellow, text, NOTICE_SECS);
            return Some(self.reload_settings());
        }
        let dialog = self.exclude.take()?;
        let choice = dialog.choices.get(dialog.selected)?.clone();
        let mut deny = self.deny_of(&dialog.subscription);
        let done = if dialog.remove {
            deny.retain(|mask| *mask != choice);
            format!("Исключение «{}» снято", dialog.node)
        } else {
            if !deny.contains(&choice) {
                deny.push(choice.clone());
            }
            format!("«{}» исключён маской «{choice}»", dialog.node)
        };
        let change = SettingChange {
            table: None,
            subscription: Some(dialog.subscription),
            key: "deny".to_owned(),
            value: SettingValue::Texts(deny),
        };
        self.begin_check(Edit {
            changes: vec![change],
            done,
            row: None,
            warn: None,
        })
    }

    fn on_settings(&mut self, result: Result<SettingsView, String>) {
        match result {
            Ok(view) => {
                self.settings_state = SettingsState::Ready;
                self.setting_error = None;
                self.set_view(view);
                if let Some(dialog) = self.pending_dialog.take() {
                    match dialog {
                        PendingDialog::Exclude(node) => self.open_exclude_dialog(&node),
                        PendingDialog::SubMasks { subscription } => {
                            self.open_sub_edit(subscription, ListKind::Allow);
                        }
                    }
                }
            }
            Err(error) => {
                let (cause, _) = split_lines(&error);
                let cause = clip(cause);
                self.settings_state = SettingsState::Failed(cause.clone());
                self.push_log(
                    Tone::Yellow,
                    &format!("настройки демона не получены: {cause}"),
                );
                if self.pending_dialog.take().is_some() {
                    let text = format!("Настройки не загружены: {cause}");
                    self.notify(Tone::Red, &text, RESULT_SECS);
                }
            }
        }
    }

    /// `r` на «Настройках»: повторить запрос после ошибки.
    fn retry_settings(&mut self) -> Effect {
        self.reload_settings()
    }

    fn toggle_excluded(&mut self) {
        if self.tab == Tab::Nodes {
            self.filters.hide_excluded = !self.filters.hide_excluded;
            self.refilter();
            let text = if self.filters.hide_excluded {
                "Исключённые узлы скрыты"
            } else {
                "Исключённые узлы показаны"
            };
            self.notify(Tone::Green, text, NOTICE_SECS);
        }
    }

    fn page(&self) -> usize {
        self.rows.saturating_sub(1).max(1)
    }

    fn move_to(&mut self, index: usize) {
        self.details_offset = 0;
        self.cursor = index.min(self.visible.len().saturating_sub(1));
        self.cursor_id = self.current().map(|node| node.id.clone());
        self.scroll_to_cursor();
    }

    fn move_down(&mut self, by: usize) {
        self.move_to(self.cursor.saturating_add(by));
    }

    fn move_up(&mut self, by: usize) {
        self.move_to(self.cursor.saturating_sub(by));
    }

    fn scroll_to_cursor(&mut self) {
        if self.cursor < self.offset {
            self.offset = self.cursor;
        } else if self.cursor >= self.offset + self.rows {
            self.offset = self.cursor + 1 - self.rows;
        }
        self.offset = self
            .offset
            .min(self.visible.len().saturating_sub(self.rows));
    }

    fn position_where(&self, wanted: impl Fn(&Node) -> bool) -> Option<usize> {
        self.visible
            .iter()
            .position(|index| self.nodes.get(*index).is_some_and(&wanted))
    }

    /// Пересчитывает видимые узлы; курсор остаётся на том же узле, а если его нет,
    /// на той же позиции. Пока курсор не двигали, он стоит на выбранном узле.
    fn refilter(&mut self) {
        let needle = self.filters.text.text().trim().to_lowercase();
        let subscription = self.filters.subscription.as_deref();
        let hide_dead = self.filters.hide_dead;
        let masks: Vec<Pattern> = self
            .filters
            .hidden
            .iter()
            .map(|mask| Pattern::new(mask))
            .collect();
        let hide_excluded = self.filters.hide_excluded;
        let names = self.names;
        self.visible = self
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, node)| {
                let alive = node.selected || node.status != NodeStatus::Dead;
                let masked = masks.iter().any(|mask| mask.matches(&node.name));
                let searchable = |text: &str| text.to_lowercase().contains(&needle);
                let found = needle.is_empty()
                    || searchable(&node.id)
                    || searchable(&node.subscription)
                    || searchable(&node.name)
                    || searchable(&display_name(&node.name, names));
                (!hide_dead || alive)
                    && !masked
                    && (!hide_excluded || !node.excluded)
                    && subscription.is_none_or(|name| node.subscription == name)
                    && found
            })
            .map(|(index, _)| index)
            .collect();
        let by = self.filters.sort;
        let descending = self.filters.descending;
        let nodes = &self.nodes;
        self.visible
            .sort_by(|a, b| order(&nodes[*a], &nodes[*b], by, descending, names));
        let found = match &self.cursor_id {
            Some(id) => self.position_where(|node| node.id == *id),
            None => self.position_where(|node| node.selected),
        };
        self.cursor = found.unwrap_or(self.cursor);
        self.cursor = self.cursor.min(self.visible.len().saturating_sub(1));
        self.cursor_id = self.current().map(|node| node.id.clone());
        if self.tab == Tab::Nodes && self.current().is_none() {
            self.focus = Focus::Table;
            if self.screen_width < NODE_SPLIT {
                self.details = false;
            }
        }
        self.scroll_to_cursor();
    }
}

/// Есть ли в ответе демона эта таблица и ключ (маски подписок сюда не относятся).
fn is_setting(item: &SettingItem, table: &str, key: &str) -> bool {
    item.subscription.is_none() && item.table.as_deref() == Some(table) && item.key == key
}

impl App {
    /// Что показывает строка: значение, откуда оно взято и можно ли его менять.
    pub(super) fn shown(&self, setting: Setting) -> Shown {
        if setting == Setting::Rules {
            let value = match &self.rules {
                Some(rules) if rules.rules.is_empty() => "нет".to_owned(),
                Some(rules) => format!("{} правил", rules.rules.len()),
                None => "редактор".to_owned(),
            };
            return Shown {
                value,
                source: "из файла".to_owned(),
                enabled: true,
            };
        }
        if setting == Setting::Names {
            return Shown {
                value: names_label(self.names).to_owned(),
                source: "вид TUI".to_owned(),
                enabled: true,
            };
        }
        if setting == Setting::Colors {
            let (value, source) = if self.color_allowed {
                (self.color_mode.label().to_owned(), "вид TUI")
            } else {
                (
                    ColorMode::None.label().to_owned(),
                    "цвет отключён терминалом",
                )
            };
            return Shown {
                value,
                source: source.to_owned(),
                enabled: true,
            };
        }
        match self.setting_item(setting) {
            Some(item) => Shown {
                value: value_text(&item.value, setting),
                source: item.source.clone(),
                enabled: true,
            },
            None if self.settings_state == SettingsState::Loading => Shown {
                value: "…".to_owned(),
                source: "загрузка".to_owned(),
                enabled: false,
            },
            None => Shown {
                value: "—".to_owned(),
                source: self.missing_reason(setting).to_owned(),
                enabled: false,
            },
        }
    }

    /// Почему у строки нет значения: демон не ответил или kill switch вне режима шлюза.
    fn missing_reason(&self, setting: Setting) -> &'static str {
        if self.view.is_none() {
            "нет данных"
        } else if setting == Setting::KillSwitch {
            "только в режиме шлюза"
        } else {
            "нет в ответе демона"
        }
    }

    fn setting_item(&self, setting: Setting) -> Option<&SettingItem> {
        let (table, key) = setting.place()?;
        let view = self.view.as_ref()?;
        view.items.iter().find(|item| is_setting(item, table, key))
    }

    /// Новые настройки демона: по ним показываются строки и маски исключений.
    /// Списки масок обновляются по подпискам, а не заменяются целиком: ответ без
    /// части списков (например, после внешнего изменения) не должен затирать кэш.
    fn set_view(&mut self, view: SettingsView) {
        for (name, masks) in deny_lists(&view) {
            if let Some((_, old)) = self.deny.iter_mut().find(|(sub, _)| *sub == name) {
                *old = masks;
            } else {
                self.deny.push((name, masks));
            }
        }
        for (name, kind, masks) in sub_lists(&view) {
            if let Some((_, _, old)) = self
                .sub_lists
                .iter_mut()
                .find(|(sub, list, _)| *sub == name && *list == kind)
            {
                *old = masks;
            } else {
                self.sub_lists.push((name, kind, masks));
            }
        }
        self.view = Some(view);
        self.refilter();
    }

    /// Выбирает строку «Настроек». Ошибка прошлой попытки относилась к старой строке.
    fn select_setting(&mut self, index: usize) {
        self.setting_cursor = index.min(Setting::ALL.len() - 1);
        self.setting_error = None;
    }

    /// Держит выбранную строку на экране; `rows` — сколько строк помещается.
    pub(super) fn keep_setting_visible(&mut self, rows: usize) {
        let rows = rows.max(1);
        if self.setting_cursor < self.setting_offset {
            self.setting_offset = self.setting_cursor;
        } else if self.setting_cursor >= self.setting_offset + rows {
            self.setting_offset = self.setting_cursor + 1 - rows;
        }
    }

    /// Держит выбранную подписку на экране и запоминает, сколько строк помещается.
    pub(super) fn keep_sub_visible(&mut self, rows: usize) {
        let rows = rows.max(1);
        self.sub_rows = rows;
        let count = self.subscription_count();
        self.sub_cursor = self.sub_cursor.min(count.saturating_sub(1));
        if self.sub_cursor < self.sub_offset {
            self.sub_offset = self.sub_cursor;
        } else if self.sub_cursor >= self.sub_offset + rows {
            self.sub_offset = self.sub_cursor + 1 - rows;
        }
        self.sub_offset = self.sub_offset.min(count.saturating_sub(rows));
    }

    fn subscription_count(&self) -> usize {
        self.status.as_ref().map_or_else(
            || self.subscription_names().len(),
            |status| status.subscriptions.len(),
        )
    }

    /// `m` на вкладке «Подписки»: правка масок выбранной подписки, сначала `allow`.
    /// Как и `x`, диалог открывается только по свежим настройкам демона.
    fn start_sub_edit(&mut self) -> Option<Effect> {
        if self.saving_blocked() {
            return None;
        }
        let Some(subscription) = self.subscription_names().get(self.sub_cursor).cloned() else {
            self.notify(Tone::Yellow, "Нет подписки для правки масок", NOTICE_SECS);
            return None;
        };
        self.request_settings_for(PendingDialog::SubMasks { subscription })
    }

    fn open_sub_edit(&mut self, subscription: String, kind: ListKind) {
        let mut originals: [Vec<String>; 3] = Default::default();
        for list in ListKind::ALL {
            originals[list.index()] = self.sub_masks(&subscription, list);
        }
        let drafts = originals.clone();
        let text = LineEdit::new(drafts[kind.index()].join(", "));
        self.sub_edit = Some(SubEdit {
            subscription,
            kind,
            text,
            drafts: drafts.map(|masks| masks.join(", ")),
            originals,
        });
        self.input = InputMode::SubMasks;
    }

    fn sub_masks(&self, subscription: &str, kind: ListKind) -> Vec<String> {
        self.sub_lists
            .iter()
            .find(|(name, list, _)| name.as_str() == subscription && *list == kind)
            .map(|(_, _, masks)| masks.clone())
            .unwrap_or_default()
    }

    /// Сколько узлов подписки задевает список масок. Для `allow` — те, что он отсекает.
    pub(super) fn sub_affected(&self, subscription: &str, kind: ListKind, text: &str) -> usize {
        let masks: Vec<Pattern> = split_masks(text)
            .iter()
            .map(|mask| Pattern::new(mask))
            .collect();
        self.nodes
            .iter()
            .filter(|node| node.subscription == subscription)
            .filter(|node| {
                let hit = masks.iter().any(|pattern| pattern.matches(&node.name));
                match kind {
                    ListKind::Allow => !masks.is_empty() && !hit,
                    ListKind::Deny | ListKind::Priority => hit,
                }
            })
            .count()
    }

    fn sub_masks_key(&mut self, key: KeyEvent) -> Option<Effect> {
        match key.code {
            KeyCode::Esc => self.close_sub_edit(),
            KeyCode::Enter => return self.save_sub_edit(),
            KeyCode::Tab => self.switch_sub_list(true),
            KeyCode::BackTab => self.switch_sub_list(false),
            _ => {
                if let Some(edit) = self.sub_edit.as_mut() {
                    edit_key(&mut edit.text, &key, MASKS_MAX);
                }
            }
        }
        None
    }

    /// Tab переключает список: введённое остаётся в черновике и возвращается обратно.
    fn switch_sub_list(&mut self, forward: bool) {
        let Some(edit) = self.sub_edit.as_mut() else {
            return;
        };
        let draft = edit.text.text().to_owned();
        edit.drafts[edit.kind.index()] = draft;
        let kind = edit.kind.step(forward);
        edit.kind = kind;
        edit.text = LineEdit::new(edit.drafts[kind.index()].clone());
    }

    fn close_sub_edit(&mut self) {
        self.sub_edit = None;
        self.input = InputMode::Normal;
        self.notify(Tone::Yellow, "Маски не изменены", NOTICE_SECS);
    }

    /// Enter: изменённые списки уходят на проверку, дальше как у остальных изменений.
    fn save_sub_edit(&mut self) -> Option<Effect> {
        if self.saving_blocked() {
            return None;
        }
        if !self.settings_ready() {
            let text = "Настройки ещё не загружены: обновляю";
            self.notify(Tone::Yellow, text, NOTICE_SECS);
            return Some(self.reload_settings());
        }
        let mut edit = self.sub_edit.take()?;
        let draft = edit.text.text().to_owned();
        edit.drafts[edit.kind.index()] = draft;
        self.input = InputMode::Normal;
        let mut changes = Vec::new();
        let mut names = Vec::new();
        for kind in ListKind::ALL {
            if !edit.dirty(kind) {
                continue;
            }
            changes.push(SettingChange {
                table: None,
                subscription: Some(edit.subscription.clone()),
                key: kind.key().to_owned(),
                value: SettingValue::Texts(split_masks(&edit.drafts[kind.index()])),
            });
            names.push(kind.title());
        }
        if changes.is_empty() {
            self.notify(Tone::Yellow, "Маски не изменены", NOTICE_SECS);
            return None;
        }
        let done = if names.len() == 1 {
            format!("«{}»: {} сохранены", edit.subscription, names[0])
        } else {
            format!(
                "«{}»: обновлены списки {}",
                edit.subscription,
                names.join(", ")
            )
        };
        self.begin_check(Edit {
            changes,
            done,
            row: None,
            warn: None,
        })
    }

    /// `[` и `]`: подписка на одно место выше или ниже. Порядок подписок — их приоритет.
    fn move_sub(&mut self, up: bool) -> Option<Effect> {
        if self.saving_blocked() {
            return None;
        }
        let names: Vec<String> = self.status.as_ref().map_or_else(Vec::new, |status| {
            status
                .subscriptions
                .iter()
                .map(|sub| sub.name.clone())
                .collect()
        });
        let Some(name) = names.get(self.sub_cursor).cloned() else {
            self.notify(Tone::Yellow, "Нет подписки для перестановки", NOTICE_SECS);
            return None;
        };
        let target = if up {
            self.sub_cursor.checked_sub(1)
        } else {
            self.sub_cursor.checked_add(1)
        };
        let Some(to) = target.filter(|to| *to < names.len()) else {
            let text = if up {
                "Подписка уже первая"
            } else {
                "Подписка уже последняя"
            };
            self.notify(Tone::Yellow, text, NOTICE_SECS);
            return None;
        };
        let change = SettingChange {
            table: None,
            subscription: Some(name.clone()),
            key: "position".to_owned(),
            value: SettingValue::Number(i64::try_from(to).unwrap_or(i64::MAX)),
        };
        self.sub_move = Some(to);
        let effect = self.begin_check(Edit {
            changes: vec![change],
            done: format!("«{name}» теперь на месте {}", to + 1),
            row: None,
            warn: None,
        });
        if effect.is_none() {
            self.sub_move = None;
        }
        effect
    }

    /// Enter, пробел или клик по значению: переключает, меняет по кругу или открывает поле.
    fn activate(&mut self, index: usize) -> Option<Effect> {
        let setting = *Setting::ALL.get(index)?;
        if setting == Setting::Rules {
            return self.open_rules();
        }
        if setting == Setting::Names {
            return Some(self.toggle_names());
        }
        if setting == Setting::Colors {
            return Some(self.cycle_colors());
        }
        if self.saving.is_some() {
            self.notify(Tone::Yellow, "Настройки уже сохраняются", NOTICE_SECS);
            return None;
        }
        if let SettingsState::Failed(error) = &self.settings_state {
            let text = format!("Настройки не загрузились: {error}; r — повторить");
            self.notify(Tone::Yellow, &text, NOTICE_SECS);
            return None;
        }
        let Some(item) = self.setting_item(setting) else {
            let text = if self.view.is_none() {
                "Настройки демона ещё не получены"
            } else if setting == Setting::KillSwitch {
                "Killswitch меняется только в режиме шлюза"
            } else {
                "Этой настройки нет в ответе демона"
            };
            self.notify(Tone::Yellow, text, NOTICE_SECS);
            return None;
        };
        let value = item.value.clone();
        match (setting, value) {
            (Setting::LogLevel, value) => {
                let next = SettingValue::Text(next_level(&value).to_owned());
                self.begin_edit(setting, next)
            }
            (_, SettingValue::Bool(on)) => self.begin_edit(setting, SettingValue::Bool(!on)),
            _ => {
                self.open_field(index);
                None
            }
        }
    }

    /// Клик по уровню журнала: сразу выбранный уровень, без перебора.
    fn choose_level(&mut self, level: &'static str) -> Option<Effect> {
        if self.saving_blocked() {
            return None;
        }
        self.select_setting(Setting::LogLevel.row());
        if let SettingsState::Failed(error) = &self.settings_state {
            let text = format!("Настройки не загрузились: {error}; r — повторить");
            self.notify(Tone::Yellow, &text, NOTICE_SECS);
            return None;
        }
        if self.view.is_none() {
            self.notify(
                Tone::Yellow,
                "Настройки демона ещё не получены",
                NOTICE_SECS,
            );
            return None;
        }
        let wanted = SettingValue::Text(level.to_owned());
        if self
            .setting_item(Setting::LogLevel)
            .is_some_and(|item| item.value == wanted)
        {
            return None;
        }
        self.begin_edit(Setting::LogLevel, wanted)
    }

    /// Новое значение строки уходит на проверку; подтверждение спросим, если оно нужно.
    fn begin_edit(&mut self, setting: Setting, value: SettingValue) -> Option<Effect> {
        let (table, key) = setting.place()?;
        let done = format!("{}: {}", setting.title(), value_text(&value, setting));
        let warn = setting.warning(&value).map(str::to_owned);
        let edit = Edit {
            changes: vec![SettingChange {
                table: Some(table.to_owned()),
                subscription: None,
                key: key.to_owned(),
                value,
            }],
            done,
            row: Some(setting.row()),
            warn,
        };
        self.begin_check(edit)
    }

    /// Открывает поле правки с текущим значением; Enter его сохранит.
    fn open_field(&mut self, index: usize) {
        let Some(setting) = Setting::ALL.get(index).copied() else {
            return;
        };
        let text = self
            .setting_item(setting)
            .map_or_else(String::new, |item| value_text(&item.value, setting));
        self.field = LineEdit::new(text);
        self.field_row = Some(index);
        self.input = InputMode::Field;
    }

    /// Enter в поле: проверяет текст и отправляет изменение. Ошибка текста — у строки, поле
    /// остаётся открытым, чтобы его поправить.
    fn commit_field(&mut self) -> Option<Effect> {
        if self.saving_blocked() {
            return None;
        }
        let index = self.field_row.unwrap_or(self.setting_cursor);
        let setting = *Setting::ALL.get(index)?;
        match parse_field(setting, self.field.text().trim()) {
            Ok(value) => {
                self.input = InputMode::Normal;
                self.field_row = None;
                self.begin_edit(setting, value)
            }
            Err(problem) => {
                self.setting_error = Some((index, problem.to_owned()));
                None
            }
        }
    }

    /// Запускает проверку, если другой запрос не идёт.
    fn begin_check(&mut self, edit: Edit) -> Option<Effect> {
        if self.saving.is_some() {
            self.notify(Tone::Yellow, "Настройки уже сохраняются", NOTICE_SECS);
            return None;
        }
        self.saving = Some(self.now);
        self.setting_error = None;
        Some(Effect::Check(edit))
    }

    /// Итог проверки: без вопросов сразу сохраняем, иначе спрашиваем подтверждение.
    fn on_checked(&mut self, edit: Edit, result: Result<Reloaded, String>) -> Option<Effect> {
        match result {
            Ok(reloaded) => self.after_check(edit, &reloaded),
            Err(error) => {
                self.saving = None;
                self.sub_move = None;
                self.setting_failed(edit.row, &error);
                None
            }
        }
    }

    fn after_check(&mut self, edit: Edit, reloaded: &Reloaded) -> Option<Effect> {
        let mut lines = Vec::new();
        if let Some(warn) = &edit.warn {
            lines.push(warn.clone());
        }
        if reloaded.xray_restart {
            lines.push(RESTART_TEXT.to_owned());
        }
        if lines.is_empty() {
            return Some(Effect::Apply(edit));
        }
        self.saving = None;
        self.confirm = Some(Confirm {
            question: lines.join("; "),
            kind: ConfirmKind::Edit(edit),
        });
        None
    }

    fn on_applied(&mut self, edit: &Edit, result: Result<ApplyOutcome, String>) {
        self.saving = None;
        match result {
            Ok(outcome) => {
                if let Some(to) = self.sub_move.take() {
                    self.sub_cursor = to;
                }
                // Демон принял изменение: даже если свежий вид не пришёл, форма
                // снова готова к правкам, а ошибка обновления — жёлтое предупреждение.
                self.settings_state = SettingsState::Ready;
                self.on_saved(edit, &outcome.reloaded, outcome.view);
            }
            Err(error) => {
                self.sub_move = None;
                self.setting_failed(edit.row, &error);
            }
        }
    }

    /// Изменение сохранено: форма получает новые значения, журнал и строка состояния — итог.
    /// Если свежие настройки не загрузились, сохранение всё равно успешно, а форма просит `r`.
    fn on_saved(&mut self, edit: &Edit, reloaded: &Reloaded, view: Result<SettingsView, String>) {
        let (text, tone) = saved_message(&edit.done, reloaded);
        match view {
            Ok(view) => {
                self.set_view(view);
                self.setting_error = None;
                self.push_log(tone, &text);
                self.notify(tone, &text, RESULT_SECS);
            }
            Err(error) => {
                let (cause, _) = split_lines(&error);
                let cause = clip(cause);
                let warning = format!(
                    "{text}; сохранено, но свежие настройки не загрузились: {cause}; r — обновить"
                );
                self.push_log(Tone::Yellow, &warning);
                self.notify(Tone::Yellow, &warning, RESULT_SECS);
            }
        }
    }

    /// Ошибка сохранения или проверки: журнал и строка состояния получают весь текст в одну
    /// строку, у строки «Настроек» остаётся тот же текст, обрезанный по ширине.
    fn setting_failed(&mut self, row: Option<usize>, error: &str) {
        let text = one_line(error);
        if let Some(row) = row {
            self.setting_error = Some((row, clip(&text)));
        }
        self.push_log(Tone::Red, &text);
        self.notify(Tone::Red, &text, RESULT_SECS);
    }

    fn default_subscription_name(&self) -> String {
        let names: Vec<&str> = self.status.as_ref().map_or_else(Vec::new, |status| {
            status
                .subscriptions
                .iter()
                .map(|sub| sub.name.as_str())
                .collect()
        });
        for name in ["main", "backup"] {
            if !names.contains(&name) {
                return name.to_owned();
            }
        }
        let mut index = 3;
        loop {
            let name = index.to_string();
            if !names.contains(&name.as_str()) {
                return name;
            }
            index += 1;
        }
    }

    /// Отказ изменяющим действиям, пока предыдущее сохранение не завершилось.
    fn saving_blocked(&mut self) -> bool {
        if self.saving.is_some() {
            self.notify(Tone::Yellow, "Настройки уже сохраняются", NOTICE_SECS);
            true
        } else {
            false
        }
    }

    fn start_sub_add(&mut self) -> Option<Effect> {
        if self.saving_blocked() {
            return None;
        }
        self.sub_form = Some(SubForm {
            editing: None,
            name: LineEdit::new(self.default_subscription_name()),
            url: LineEdit::default(),
            app: 0,
            platform: 0,
            focus: 0,
            error: None,
        });
        self.input = InputMode::SubForm;
        None
    }

    fn start_sub_edit_form(&mut self) -> Option<Effect> {
        if self.saving_blocked() {
            return None;
        }
        let Some(sub) = self
            .status
            .as_ref()
            .and_then(|status| status.subscriptions.get(self.sub_cursor))
            .cloned()
        else {
            self.notify(Tone::Yellow, "Нет подписки для изменения", NOTICE_SECS);
            return None;
        };
        let app = APPS.iter().position(|name| *name == sub.app).unwrap_or(0);
        let platforms = platform_options(APPS[app]);
        let platform = platforms
            .iter()
            .position(|name| *name == sub.platform)
            .unwrap_or(0);
        self.sub_form = Some(SubForm {
            editing: Some(sub.name.clone()),
            name: LineEdit::new(sub.name),
            url: LineEdit::default(),
            app,
            platform,
            focus: 1,
            error: None,
        });
        self.input = InputMode::SubForm;
        None
    }

    fn start_sub_delete(&mut self) -> Option<Effect> {
        if self.saving_blocked() {
            return None;
        }
        let Some(sub) = self
            .status
            .as_ref()
            .and_then(|status| status.subscriptions.get(self.sub_cursor))
            .cloned()
        else {
            self.notify(Tone::Yellow, "Нет подписки для удаления", NOTICE_SECS);
            return None;
        };
        self.confirm = Some(Confirm {
            question: format!(
                "Удалить подписку «{}» из файла настроек? Изменение вступит в силу после перезапуска raycat.",
                sub.name
            ),
            kind: ConfirmKind::DeleteSubscription(sub.name),
        });
        None
    }

    fn close_sub_form(&mut self) {
        if self.saving.is_some() {
            self.notify(
                Tone::Yellow,
                "Идёт сохранение: дождитесь ответа",
                NOTICE_SECS,
            );
            return;
        }
        if self.sub_form.take().is_some() {
            if self.input == InputMode::SubForm {
                self.input = InputMode::Normal;
            }
            self.notify(Tone::Yellow, "Подписка не изменена", NOTICE_SECS);
        }
    }

    fn cycle_sub_focus(&mut self, forward: bool) {
        let Some(form) = self.sub_form.as_mut() else {
            return;
        };
        let order: &[usize] = if form.editing.is_some() {
            &[1, 2, 3]
        } else {
            &[0, 1, 2, 3]
        };
        let current = order
            .iter()
            .position(|field| *field == form.focus)
            .unwrap_or(0);
        let next = if forward {
            (current + 1) % order.len()
        } else {
            (current + order.len() - 1) % order.len()
        };
        form.focus = order[next];
    }

    fn sub_form_key(&mut self, key: KeyEvent) -> Option<Effect> {
        let focus = self.sub_form.as_ref().map_or(0, |form| form.focus);
        match key.code {
            KeyCode::Esc => {
                self.close_sub_form();
                return None;
            }
            KeyCode::Tab | KeyCode::Down => self.cycle_sub_focus(true),
            KeyCode::BackTab | KeyCode::Up => self.cycle_sub_focus(false),
            KeyCode::Enter => return self.submit_sub_form(),
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') if focus == 2 => {
                if let Some(form) = self.sub_form.as_mut() {
                    let step = if matches!(key.code, KeyCode::Left) {
                        APPS.len() - 1
                    } else {
                        1
                    };
                    form.app = (form.app + step) % APPS.len();
                    let platforms = platform_options(APPS[form.app]);
                    form.platform = form.platform.min(platforms.len().saturating_sub(1));
                }
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') if focus == 3 => {
                if let Some(form) = self.sub_form.as_mut() {
                    let app = APPS.get(form.app).copied().unwrap_or(APPS[0]);
                    let count = platform_options(app).len().max(1);
                    let step = if matches!(key.code, KeyCode::Left) {
                        count - 1
                    } else {
                        1
                    };
                    form.platform = (form.platform + step) % count;
                }
            }
            _ => {
                if let Some(form) = self.sub_form.as_mut() {
                    match focus {
                        0 => {
                            edit_key(&mut form.name, &key, 64);
                        }
                        1 => {
                            edit_key(&mut form.url, &key, 2048);
                        }
                        _ => {}
                    }
                }
            }
        }
        None
    }

    fn submit_sub_form(&mut self) -> Option<Effect> {
        if self.saving_blocked() {
            return None;
        }
        let form = self.sub_form.as_ref()?;
        let name = form.name.text().trim().to_owned();
        let url = form.url.text().trim().to_owned();
        let app = APPS.get(form.app).copied().unwrap_or(APPS[0]);
        let platforms = platform_options(app);
        let platform = platforms
            .get(form.platform)
            .copied()
            .unwrap_or(platforms[0]);
        let problem = if form.editing.is_none() && name.is_empty() {
            Some("Введите имя подписки")
        } else if form.editing.is_none() && url.is_empty() {
            Some("Введите ссылку подписки")
        } else {
            None
        };
        if let Some(problem) = problem {
            if let Some(form) = self.sub_form.as_mut() {
                form.error = Some(problem.to_owned());
            }
            return None;
        }
        let action = match &form.editing {
            Some(original) => SubscriptionAction::Edit {
                name: original.clone(),
                url: (!url.is_empty()).then_some(url),
                app: app.to_owned(),
                platform: platform.to_owned(),
            },
            None => SubscriptionAction::Add {
                name,
                url,
                app: app.to_owned(),
                platform: platform.to_owned(),
            },
        };
        self.saving = Some(self.now);
        Some(Effect::Subscription(action))
    }

    fn on_subscription(&mut self, result: Result<Reloaded, String>) {
        self.saving = None;
        let from_form = self.sub_form.is_some();
        let editing = self
            .sub_form
            .as_ref()
            .is_some_and(|form| form.editing.is_some());
        match result {
            Ok(reloaded) => {
                if from_form {
                    self.sub_form = None;
                    self.input = InputMode::Normal;
                }
                let done = match (from_form, editing) {
                    (true, true) => "Подписка изменена",
                    (true, false) => "Подписка добавлена",
                    (false, _) => "Подписка удалена",
                };
                let (text, tone) = saved_message(done, &reloaded);
                self.push_log(tone, &text);
                self.notify(tone, &text, RESULT_SECS);
            }
            Err(error) => {
                let text = one_line(&error);
                if let Some(form) = self.sub_form.as_mut() {
                    form.error = Some(clip(&text));
                } else {
                    self.fail(&format!("Не удалось изменить подписку: {text}"));
                }
            }
        }
    }

    /// Почему редактор правил ещё нельзя менять: загрузка, ошибка или нет ответа.
    fn rule_readiness_problem(&self) -> Option<&'static str> {
        if self.rules_loading {
            Some("Правила ещё загружаются")
        } else if self.rules_error.is_some() {
            Some("Правила не загрузились: нажмите r, чтобы повторить")
        } else if self.rules.is_none() {
            Some("Правила ещё не загружены: нажмите r")
        } else {
            None
        }
    }

    fn require_rules_ready(&mut self) -> bool {
        if self.saving_blocked() {
            return false;
        }
        if let Some(problem) = self.rule_readiness_problem() {
            self.notify(Tone::Yellow, problem, NOTICE_SECS);
            return false;
        }
        true
    }

    fn open_rules(&mut self) -> Option<Effect> {
        if self.saving_blocked() {
            return None;
        }
        self.input = InputMode::Rules;
        self.rules_error = None;
        self.rules_loading = true;
        Some(Effect::LoadRouting)
    }

    fn rules_key(&mut self, key: KeyEvent) -> Option<Effect> {
        let len = self.rules.as_ref().map_or(0, |rules| rules.rules.len());
        match key.code {
            KeyCode::Esc => {
                self.input = InputMode::Normal;
            }
            KeyCode::Char('r') => {
                if self.saving_blocked() {
                    return None;
                }
                if self.rules_loading {
                    self.notify(Tone::Yellow, "Правила уже загружаются", NOTICE_SECS);
                    return None;
                }
                self.rules_error = None;
                self.rules_loading = true;
                return Some(Effect::LoadRouting);
            }
            KeyCode::Char('a') => self.open_rule_form(None),
            KeyCode::Enter | KeyCode::Char('e') => {
                if !self.require_rules_ready() {
                    return None;
                }
                if let Some(rules) = self.rules.as_ref() {
                    if rules.rules.is_empty() {
                        self.notify(Tone::Yellow, "Правил пока нет: нажмите a", NOTICE_SECS);
                    } else {
                        let index = self.rules_cursor.min(rules.rules.len().saturating_sub(1));
                        self.open_rule_form(Some(index));
                    }
                }
            }
            KeyCode::Char('d') | KeyCode::Delete => self.start_delete_rule(),
            KeyCode::Char('[') => return self.move_rule(true),
            KeyCode::Char(']') => return self.move_rule(false),
            KeyCode::Up | KeyCode::Char('k') => {
                self.rules_cursor = self.rules_cursor.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.rules_cursor = self
                    .rules_cursor
                    .saturating_add(1)
                    .min(len.saturating_sub(1));
            }
            KeyCode::PageUp => {
                self.rules_cursor = self.rules_cursor.saturating_sub(self.rules_rows.max(1));
            }
            KeyCode::PageDown => {
                self.rules_cursor = self
                    .rules_cursor
                    .saturating_add(self.rules_rows.max(1))
                    .min(len.saturating_sub(1));
            }
            KeyCode::Home => self.rules_cursor = 0,
            KeyCode::End => self.rules_cursor = len.saturating_sub(1),
            _ => {}
        }
        None
    }

    fn open_rule_form(&mut self, index: Option<usize>) {
        if !self.require_rules_ready() {
            return;
        }
        let (editing, action, domains, ips) = match index {
            Some(index) => {
                let Some(rule) = self
                    .rules
                    .as_ref()
                    .and_then(|rules| rules.rules.get(index))
                    .cloned()
                else {
                    return;
                };
                let action = ACTIONS
                    .iter()
                    .position(|name| *name == rule.action)
                    .unwrap_or(0);
                (
                    Some(index),
                    action,
                    rule.domains.join(", "),
                    rule.ips.join(", "),
                )
            }
            None => (None, 0, String::new(), String::new()),
        };
        self.rule_form = Some(RuleForm {
            editing,
            action,
            domains: LineEdit::new(domains),
            ips: LineEdit::new(ips),
            focus: 1,
            error: None,
        });
        self.input = InputMode::RuleForm;
    }

    fn close_rule_form(&mut self) {
        if self.saving_blocked() {
            return;
        }
        if self.rule_form.take().is_some() {
            self.input = InputMode::Rules;
            self.notify(Tone::Yellow, "Правило не изменено", NOTICE_SECS);
        }
    }

    fn rule_form_key(&mut self, key: KeyEvent) -> Option<Effect> {
        let focus = self.rule_form.as_ref().map_or(0, |form| form.focus);
        match key.code {
            KeyCode::Esc => self.close_rule_form(),
            KeyCode::Tab | KeyCode::Down => {
                if let Some(form) = self.rule_form.as_mut() {
                    form.focus = (form.focus + 1) % 3;
                }
            }
            KeyCode::BackTab | KeyCode::Up => {
                if let Some(form) = self.rule_form.as_mut() {
                    form.focus = (form.focus + 2) % 3;
                }
            }
            KeyCode::Enter => return self.submit_rule_form(),
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') if focus == 0 => {
                if let Some(form) = self.rule_form.as_mut() {
                    let step = if matches!(key.code, KeyCode::Left) {
                        ACTIONS.len() - 1
                    } else {
                        1
                    };
                    form.action = (form.action + step) % ACTIONS.len();
                }
            }
            _ => {
                if let Some(form) = self.rule_form.as_mut() {
                    match focus {
                        1 => {
                            edit_key(&mut form.domains, &key, MASKS_MAX);
                        }
                        2 => {
                            edit_key(&mut form.ips, &key, MASKS_MAX);
                        }
                        _ => {}
                    }
                }
            }
        }
        None
    }

    fn submit_rule_form(&mut self) -> Option<Effect> {
        if self.saving_blocked() {
            return None;
        }
        if let Some(problem) = self.rule_readiness_problem() {
            if let Some(form) = self.rule_form.as_mut() {
                form.error = Some(problem.to_owned());
            }
            return None;
        }
        let form = self.rule_form.as_ref()?;
        let domains = split_masks(form.domains.text());
        let ips = split_masks(form.ips.text());
        if domains.is_empty() && ips.is_empty() {
            if let Some(form) = self.rule_form.as_mut() {
                form.error = Some("Укажите хотя бы один домен или подсеть".to_owned());
            }
            return None;
        }
        let action = ACTIONS.get(form.action).copied().unwrap_or(ACTIONS[0]);
        let editing = form.editing;
        let spec = RoutingRuleSpec {
            action: action.to_owned(),
            domains,
            ips,
        };
        let Some(mut rules) = self.rules.clone() else {
            if let Some(form) = self.rule_form.as_mut() {
                form.error = Some("Правила ещё не загружены: нажмите r".to_owned());
            }
            return None;
        };
        if let Some(index) = editing {
            if let Some(slot) = rules.rules.get_mut(index) {
                *slot = spec;
            } else {
                if let Some(form) = self.rule_form.as_mut() {
                    form.error =
                        Some("Правило изменилось: закройте форму и откройте его заново".to_owned());
                }
                return None;
            }
        } else {
            rules.rules.push(spec);
        }
        let done = if editing.is_some() {
            "Правило изменено"
        } else {
            "Правило добавлено"
        };
        self.begin_rules(rules, done)
    }

    fn begin_rules(&mut self, rules: RoutingRules, done: &str) -> Option<Effect> {
        if self.saving_blocked() {
            return None;
        }
        if self.pending_rules.is_some() {
            self.notify(Tone::Yellow, "Правила уже сохраняются", NOTICE_SECS);
            return None;
        }
        self.saving = Some(self.now);
        self.pending_rules = Some(rules.clone());
        self.pending_rules_done = Some(done.to_owned());
        Some(Effect::SetRoutingRules(rules))
    }

    fn start_delete_rule(&mut self) {
        if !self.require_rules_ready() {
            return;
        }
        let Some(rules) = self.rules.clone() else {
            return;
        };
        let index = self.rules_cursor.min(rules.rules.len().saturating_sub(1));
        let Some(rule) = rules.rules.get(index) else {
            self.notify(Tone::Yellow, "Правил пока нет: нажмите a", NOTICE_SECS);
            return;
        };
        let mut next = rules.clone();
        next.rules.remove(index);
        self.confirm = Some(Confirm {
            question: format!(
                "Удалить правило «{} {}»?",
                action_label(&rule.action),
                rule_items(rule)
            ),
            kind: ConfirmKind::SaveRules {
                rules: next,
                done: "Правило удалено".to_owned(),
            },
        });
    }

    fn move_rule(&mut self, up: bool) -> Option<Effect> {
        if !self.require_rules_ready() {
            return None;
        }
        let current = self.rules.clone()?;
        let index = self.rules_cursor.min(current.rules.len().saturating_sub(1));
        let target = if up {
            index.checked_sub(1)
        } else {
            index.checked_add(1).filter(|to| *to < current.rules.len())
        };
        let Some(target) = target else {
            let text = if up {
                "Правило уже первое"
            } else {
                "Правило уже последнее"
            };
            self.notify(Tone::Yellow, text, NOTICE_SECS);
            return None;
        };
        let mut next = current;
        next.rules.swap(index, target);
        self.rule_move = Some(target);
        let done = if up {
            "Правило перемещено выше"
        } else {
            "Правило перемещено ниже"
        };
        let effect = self.begin_rules(next, done);
        if effect.is_none() {
            self.rule_move = None;
        }
        effect
    }

    fn on_routing_rules(&mut self, result: Result<RoutingRules, String>) {
        self.rules_loading = false;
        match result {
            Ok(rules) => {
                self.rules_error = None;
                let len = rules.rules.len();
                self.rules = Some(rules);
                self.rules_cursor = self.rules_cursor.min(len.saturating_sub(1));
            }
            Err(error) => {
                self.rules_error = Some(clip(&one_line(&error)));
            }
        }
    }

    fn on_routing_done(&mut self, result: Result<Reloaded, String>) {
        self.saving = None;
        let from_form = self.rule_form.is_some();
        let editing = self
            .rule_form
            .as_ref()
            .is_some_and(|form| form.editing.is_some());
        let moved = self.rule_move.take();
        match result {
            Ok(reloaded) => {
                if let Some(rules) = self.pending_rules.take() {
                    let len = rules.rules.len();
                    self.rules = Some(rules);
                    let cursor = moved.unwrap_or(self.rules_cursor);
                    self.rules_cursor = cursor.min(len.saturating_sub(1));
                }
                if from_form {
                    self.rule_form = None;
                    self.input = InputMode::Rules;
                }
                let done = self.pending_rules_done.take().unwrap_or_else(|| {
                    match (from_form, editing) {
                        (true, true) => "Правило изменено",
                        (true, false) => "Правило добавлено",
                        (false, _) => "Правила маршрутизации сохранены",
                    }
                    .to_owned()
                });
                let (text, tone) = saved_message(&done, &reloaded);
                self.push_log(tone, &text);
                self.notify(tone, &text, RESULT_SECS);
            }
            Err(error) => {
                self.pending_rules = None;
                self.pending_rules_done = None;
                let text = one_line(&error);
                if let Some(form) = self.rule_form.as_mut() {
                    form.error = Some(clip(&text));
                } else {
                    self.fail(&format!("Не удалось сохранить правила: {text}"));
                }
            }
        }
    }

    fn confirm_key(&mut self, key: KeyEvent) -> Option<Effect> {
        match key.code {
            KeyCode::Enter => self.confirm_yes(),
            KeyCode::Esc => {
                self.cancel_confirm();
                None
            }
            _ => None,
        }
    }

    fn confirm_yes(&mut self) -> Option<Effect> {
        if self.saving_blocked() {
            return None;
        }
        let confirm = self.confirm.take()?;
        self.saving = Some(self.now);
        match confirm.kind {
            ConfirmKind::Edit(edit) => Some(Effect::Apply(edit)),
            ConfirmKind::DeleteSubscription(name) => {
                Some(Effect::Subscription(SubscriptionAction::Remove { name }))
            }
            ConfirmKind::SaveRules { rules, done } => {
                if self.pending_rules.is_some() {
                    self.notify(Tone::Yellow, "Правила уже сохраняются", NOTICE_SECS);
                    self.saving = None;
                    return None;
                }
                self.pending_rules = Some(rules.clone());
                self.pending_rules_done = Some(done);
                Some(Effect::SetRoutingRules(rules))
            }
        }
    }

    fn cancel_confirm(&mut self) {
        if self.confirm.take().is_some() {
            self.sub_move = None;
            self.rule_move = None;
            self.notify(Tone::Yellow, "Изменение отменено", NOTICE_SECS);
        }
    }
}

#[cfg(test)]
mod tests {
    use raycat_proto::{
        CurrentNode, Mode, SpeedtestRun, SubscriptionStatus, Tunnel, UpdateResult, XrayStatus,
    };

    use super::*;

    const NOW: u64 = 1_790_596_800;

    fn press(app: &mut App, code: KeyCode) -> Option<Effect> {
        app.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn nodes_tab(app: &mut App) {
        press(app, KeyCode::Char('2'));
    }

    fn set_pinned(app: &mut App, pinned: bool) {
        if let Some(status) = app.status.as_mut() {
            status.node = Some(CurrentNode {
                id: "main/DE-2".to_owned(),
                subscription: "main".to_owned(),
                name: "DE-2".to_owned(),
                latency_ms: Some(30),
                pinned,
                reason: None,
            });
        }
    }

    fn typed(app: &mut App, text: &str) {
        for c in text.chars() {
            press(app, KeyCode::Char(c));
        }
    }

    fn node(subscription: &str, name: &str, status: NodeStatus) -> Node {
        Node {
            id: format!("{subscription}/{name}"),
            subscription: subscription.to_owned(),
            name: name.to_owned(),
            tag: "node-001".to_owned(),
            status,
            latency_ms: (status == NodeStatus::Alive).then_some(30),
            speed_bps: None,
            speed_at: None,
            failures: 0,
            alive_for_secs: None,
            last_error: None,
            selected: false,
            pinned: false,
            protocol: None,
            transport: None,
            security: None,
            checks: Vec::new(),
            uplink_bytes: None,
            downlink_bytes: None,
            excluded: false,
        }
    }

    fn status(subscriptions: &[&str]) -> Status {
        Status {
            version: "0.1.0".to_owned(),
            mode: Mode::Gateway,
            uptime_secs: 100,
            kill_switch: Some(true),
            xray: XrayStatus {
                running: true,
                pid: Some(1),
                restarts: 0,
                api_silent_secs: Some(0),
                api_stuck: false,
            },
            tunnel: Tunnel::Working,
            node: None,
            subscriptions: subscriptions
                .iter()
                .map(|name| SubscriptionStatus {
                    name: (*name).to_owned(),
                    url: "https://sub.example.com/…1234".to_owned(),
                    title: None,
                    used_bytes: None,
                    total_bytes: None,
                    expire: None,
                    nodes: 0,
                    updated_at: None,
                    next_update: None,
                    last_error: None,
                    updating: false,
                    app: "happ".to_owned(),
                    platform: "windows".to_owned(),
                    update_interval_secs: None,
                    cut: 0,
                    note: None,
                    announce: None,
                })
                .collect(),
        }
    }

    fn snapshot(nodes: Vec<Node>) -> Msg {
        snapshot_at(nodes, Instant::now())
    }

    fn snapshot_at(nodes: Vec<Node>, at: Instant) -> Msg {
        Msg::Snapshot(Box::new(Snapshot {
            status: status(&["main", "backup"]),
            nodes: Nodes {
                selected: None,
                nodes,
            },
            at,
        }))
    }

    /// Один узел, он выбран, со счётчиками трафика.
    fn metered(name: &str, uplink: u64, downlink: u64) -> Vec<Node> {
        let mut current = node("main", name, NodeStatus::Alive);
        current.selected = true;
        current.uplink_bytes = Some(uplink);
        current.downlink_bytes = Some(downlink);
        vec![current]
    }

    fn sample() -> Vec<Node> {
        vec![
            node("main", "NL-1", NodeStatus::Alive),
            node("main", "DE-2", NodeStatus::Alive),
            node("main", "Германия 3", NodeStatus::Dead),
            node("backup", "NL-1", NodeStatus::Unknown),
            node("backup", "FI-5", NodeStatus::Alive),
        ]
    }

    fn app_with(nodes: Vec<Node>) -> App {
        let mut app = App::new(NOW);
        app.apply(snapshot(nodes));
        app
    }

    /// Приложение на вкладке «Узлы».
    fn nodes_app(nodes: Vec<Node>) -> App {
        let mut app = app_with(nodes);
        nodes_tab(&mut app);
        app
    }

    fn visible_ids(app: &App) -> Vec<&str> {
        app.visible
            .iter()
            .filter_map(|index| app.nodes.get(*index))
            .map(|node| node.id.as_str())
            .collect()
    }

    #[test]
    fn the_cursor_starts_on_the_selected_node() {
        let mut nodes = sample();
        nodes[2].selected = true;
        let app = app_with(nodes);
        assert_eq!(app.current().unwrap().id, "main/Германия 3");
        assert_eq!(app.cursor, 2);
    }

    #[test]
    fn arrows_and_vim_keys_move_the_cursor_within_bounds() {
        let mut app = nodes_app(sample());
        press(&mut app, KeyCode::Up);
        assert_eq!(app.cursor, 0);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.cursor, 2);
        press(&mut app, KeyCode::Char('k'));
        assert_eq!(app.cursor, 1);
        press(&mut app, KeyCode::End);
        assert_eq!(app.cursor, 4);
        press(&mut app, KeyCode::Down);
        assert_eq!(app.cursor, 4);
        press(&mut app, KeyCode::Home);
        assert_eq!(app.cursor, 0);
        press(&mut app, KeyCode::Char('G'));
        assert_eq!(app.cursor, 4);
        press(&mut app, KeyCode::Char('g'));
        assert_eq!(app.cursor, 0);
    }

    fn many(count: usize) -> Vec<Node> {
        (0..count)
            .map(|index| node("main", &format!("N{index:02}"), NodeStatus::Alive))
            .collect()
    }

    #[test]
    fn paging_scrolls_the_window_and_keeps_the_cursor_visible() {
        let mut app = nodes_app(many(30));
        app.set_rows(10);
        press(&mut app, KeyCode::PageDown);
        assert_eq!(app.cursor, 9);
        assert_eq!(app.offset, 0);
        press(&mut app, KeyCode::PageDown);
        assert_eq!(app.cursor, 18);
        assert_eq!(app.offset, 9);
        press(&mut app, KeyCode::End);
        assert_eq!(app.cursor, 29);
        assert_eq!(app.offset, 20);
        press(&mut app, KeyCode::PageUp);
        assert_eq!(app.cursor, 20);
        assert_eq!(app.offset, 20);
        press(&mut app, KeyCode::Up);
        assert_eq!(app.offset, 19);
        press(&mut app, KeyCode::Home);
        assert_eq!((app.cursor, app.offset), (0, 0));
    }

    #[test]
    fn the_wheel_moves_the_node_cursor_and_the_journal() {
        let mut app = nodes_app(many(30));
        let wheel = |kind| MouseEvent {
            kind,
            column: 5,
            row: 5,
            modifiers: KeyModifiers::NONE,
        };
        let at = Instant::now();
        app.handle_mouse(wheel(MouseEventKind::ScrollDown), at);
        assert_eq!(app.cursor, 3);
        app.handle_mouse(wheel(MouseEventKind::ScrollUp), at);
        assert_eq!(app.cursor, 0);
        press(&mut app, KeyCode::Char('4'));
        app.handle_mouse(wheel(MouseEventKind::ScrollUp), at);
        assert_eq!(app.journal_back, WHEEL_ROWS);
    }

    #[test]
    fn a_taller_screen_pulls_the_window_back() {
        let mut app = nodes_app(many(30));
        app.set_rows(5);
        press(&mut app, KeyCode::End);
        assert_eq!(app.offset, 25);
        app.set_rows(20);
        assert_eq!(app.offset, 10);
    }

    #[test]
    fn the_cursor_follows_its_node_when_the_list_changes() {
        let mut app = nodes_app(sample());
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        assert_eq!(app.current().unwrap().id, "main/Германия 3");
        let mut shuffled = sample();
        shuffled.rotate_left(1);
        app.apply(snapshot(shuffled));
        assert_eq!(app.current().unwrap().id, "main/Германия 3");
        assert_eq!(app.cursor, 1);
    }

    #[test]
    fn a_vanished_node_leaves_the_cursor_on_the_same_position() {
        let mut app = nodes_app(sample());
        press(&mut app, KeyCode::End);
        app.apply(snapshot(sample().into_iter().take(3).collect()));
        assert_eq!(app.cursor, 2);
        app.apply(snapshot(Vec::new()));
        assert_eq!(app.cursor, 0);
        assert!(app.current().is_none());
        assert_eq!(press(&mut app, KeyCode::Char('p')), None);
        assert!(app.notice.is_some());
    }

    #[test]
    fn the_text_filter_matches_the_id_in_any_case() {
        let mut app = nodes_app(sample());
        press(&mut app, KeyCode::Char('/'));
        assert_eq!(app.input, InputMode::Filter);
        typed(&mut app, "NL");
        assert_eq!(visible_ids(&app), ["main/NL-1", "backup/NL-1"]);
        typed(&mut app, "-1");
        press(&mut app, KeyCode::Backspace);
        press(&mut app, KeyCode::Backspace);
        assert_eq!(app.filters.text.text(), "NL");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.input, InputMode::Normal);
        assert_eq!(visible_ids(&app).len(), 2);
        press(&mut app, KeyCode::Esc);
        assert_eq!(visible_ids(&app).len(), 5);
        assert!(!app.filters.is_active(Tab::Nodes));
    }

    #[test]
    fn typing_a_subscription_name_filters_by_it() {
        let mut app = nodes_app(sample());
        press(&mut app, KeyCode::Char('/'));
        typed(&mut app, "backup/");
        assert_eq!(visible_ids(&app), ["backup/NL-1", "backup/FI-5"]);
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.input, InputMode::Normal);
        assert_eq!(app.filters.text.text(), "");
        assert_eq!(visible_ids(&app).len(), 5);
    }

    #[test]
    fn filter_input_takes_letters_that_are_commands_elsewhere() {
        let mut app = nodes_app(sample());
        press(&mut app, KeyCode::Char('/'));
        typed(&mut app, "quaUa?");
        assert!(!app.quit);
        assert_eq!(app.filters.text.text(), "quaUa?");
        assert_eq!(app.visible, Vec::<usize>::new());
        assert_eq!(press(&mut app, KeyCode::Enter), None);
    }

    #[test]
    fn ctrl_u_clears_the_filter_line_and_the_length_is_limited() {
        let mut app = nodes_app(sample());
        press(&mut app, KeyCode::Char('/'));
        typed(&mut app, "abc");
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(app.filters.text.text(), "");
        typed(&mut app, &"x".repeat(FILTER_MAX + 20));
        assert_eq!(app.filters.text.chars(), FILTER_MAX);
    }

    #[test]
    fn s_cycles_through_subscriptions_and_back_to_all() {
        let mut app = nodes_app(sample());
        press(&mut app, KeyCode::Char('s'));
        assert_eq!(app.filters.subscription.as_deref(), Some("main"));
        assert_eq!(visible_ids(&app).len(), 3);
        press(&mut app, KeyCode::Char('s'));
        assert_eq!(app.filters.subscription.as_deref(), Some("backup"));
        assert_eq!(visible_ids(&app).len(), 2);
        press(&mut app, KeyCode::Char('s'));
        assert_eq!(app.filters.subscription, None);
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.filters.subscription, None);
        assert_eq!(visible_ids(&app).len(), 5);
    }

    #[test]
    fn subscription_filter_and_text_filter_combine() {
        let mut app = nodes_app(sample());
        press(&mut app, KeyCode::Char('s'));
        press(&mut app, KeyCode::Char('/'));
        typed(&mut app, "nl");
        assert_eq!(visible_ids(&app), ["main/NL-1"]);
    }

    #[test]
    fn d_hides_dead_nodes_but_keeps_the_selected_one() {
        let mut nodes = sample();
        nodes[2].selected = true;
        let mut app = nodes_app(nodes);
        press(&mut app, KeyCode::Char('d'));
        assert!(app.filters.hide_dead);
        assert!(!visible_ids(&app).contains(&"main/Германия 3") || app.nodes[2].selected);
        assert_eq!(visible_ids(&app).len(), 5);
        let mut plain = nodes_app(sample());
        press(&mut plain, KeyCode::Char('d'));
        assert_eq!(
            visible_ids(&plain),
            ["main/NL-1", "main/DE-2", "backup/NL-1", "backup/FI-5"]
        );
        press(&mut plain, KeyCode::Char('d'));
        assert_eq!(visible_ids(&plain).len(), 5);
    }

    #[test]
    fn enter_opens_details_and_escape_closes_them_first() {
        let mut app = nodes_app(sample());
        assert_eq!(press(&mut app, KeyCode::Enter), None);
        assert!(app.details);
        press(&mut app, KeyCode::Esc);
        assert!(!app.details);
        assert!(!app.quit);
        press(&mut app, KeyCode::Esc);
        assert!(app.quit);
    }

    #[test]
    fn enter_pins_with_p_and_a_unpins() {
        let mut app = nodes_app(sample());
        press(&mut app, KeyCode::Down);
        assert_eq!(
            press(&mut app, KeyCode::Char('p')),
            Some(Effect::Pin("main/DE-2".to_owned()))
        );
        set_pinned(&mut app, true);
        assert_eq!(press(&mut app, KeyCode::Char('a')), Some(Effect::Unpin));
    }

    #[test]
    fn a_without_a_pin_says_the_node_is_automatic_and_asks_nothing() {
        let mut app = app_with(sample());
        assert_eq!(press(&mut app, KeyCode::Char('a')), None);
        assert_eq!(
            app.notice.as_ref().unwrap().text,
            "Узел и так выбирается автоматически"
        );
        set_pinned(&mut app, false);
        assert_eq!(press(&mut app, KeyCode::Char('a')), None);
        let mut fresh = App::new(NOW);
        assert_eq!(press(&mut fresh, KeyCode::Char('a')), Some(Effect::Unpin));
    }

    #[test]
    fn pin_works_on_the_filtered_list() {
        let mut app = nodes_app(sample());
        press(&mut app, KeyCode::Char('/'));
        typed(&mut app, "fi-");
        press(&mut app, KeyCode::Enter);
        assert_eq!(
            press(&mut app, KeyCode::Char('p')),
            Some(Effect::Pin("backup/FI-5".to_owned()))
        );
    }

    #[test]
    fn a_double_click_on_a_node_pins_it_and_one_click_only_selects() {
        let mut app = nodes_app(sample());
        app.hits.push(Hit::new(0, 4, 80, Target::NodeRow(1)));
        let click = |row| MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 3,
            row,
            modifiers: KeyModifiers::NONE,
        };
        let t0 = Instant::now();
        assert_eq!(app.handle_mouse(click(4), t0), None);
        assert_eq!(app.cursor, 1);
        assert_eq!(
            app.handle_mouse(click(4), t0 + Duration::from_millis(200)),
            Some(Effect::Pin("main/DE-2".to_owned()))
        );
    }

    #[test]
    fn a_click_on_a_tab_switches_to_it() {
        let mut app = app_with(sample());
        app.hits.push(Hit::new(10, 0, 8, Target::Tab(Tab::Journal)));
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 12,
            row: 0,
            modifiers: KeyModifiers::NONE,
        };
        app.handle_mouse(click, Instant::now());
        assert_eq!(app.tab, Tab::Journal);
    }

    #[test]
    fn tabs_switch_with_digits_tab_and_arrows() {
        let mut app = app_with(sample());
        assert_eq!(app.tab, Tab::Overview);
        press(&mut app, KeyCode::Char('5'));
        assert_eq!(app.tab, Tab::Settings);
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.tab, Tab::Overview);
        press(&mut app, KeyCode::Left);
        assert_eq!(app.tab, Tab::Settings);
        press(&mut app, KeyCode::BackTab);
        assert_eq!(app.tab, Tab::Journal);
        press(&mut app, KeyCode::Right);
        assert_eq!(app.tab, Tab::Settings);
    }

    #[test]
    fn update_keys_ask_for_all_or_for_the_chosen_subscription() {
        let mut app = nodes_app(sample());
        assert_eq!(
            press(&mut app, KeyCode::Char('u')),
            Some(Effect::Update(None))
        );
        assert!(app.update.is_some());
        app.apply(Msg::Updated(Ok(Updates {
            results: Vec::new(),
        })));
        assert!(app.update.is_none());
        press(&mut app, KeyCode::Char('3'));
        press(&mut app, KeyCode::Down);
        assert_eq!(
            press(&mut app, KeyCode::Char('u')),
            Some(Effect::Update(Some("backup".to_owned())))
        );
    }

    #[test]
    fn u_without_subscriptions_says_so() {
        let mut app = App::new(NOW);
        press(&mut app, KeyCode::Char('3'));
        assert_eq!(press(&mut app, KeyCode::Char('u')), None);
        assert_eq!(
            app.notice.as_ref().unwrap().text,
            "Нет подписки для обновления"
        );
    }

    #[test]
    fn a_second_update_waits_for_the_first() {
        let mut app = app_with(sample());
        press(&mut app, KeyCode::Char('u'));
        assert_eq!(press(&mut app, KeyCode::Char('u')), None);
        assert!(app.notice.as_ref().unwrap().text.contains("уже идёт"));
    }

    #[test]
    fn update_results_are_summarized_per_subscription() {
        let mut app = app_with(sample());
        press(&mut app, KeyCode::Char('u'));
        app.apply(Msg::Updated(Ok(Updates {
            results: vec![
                UpdateResult {
                    subscription: "main".to_owned(),
                    ok: true,
                    message: "узлов: 12".to_owned(),
                    nodes: Some(12),
                },
                UpdateResult {
                    subscription: "backup".to_owned(),
                    ok: false,
                    message: "панель ответила 403".to_owned(),
                    nodes: None,
                },
            ],
        })));
        assert!(app.update.is_none());
        let notice = app.notice.as_ref().unwrap();
        assert_eq!(notice.tone, Tone::Red);
        assert_eq!(
            notice.text,
            "Обновление завершено: √ main: узлов: 12; × backup: панель ответила 403"
        );
    }

    #[test]
    fn failed_actions_are_shown_and_logged_but_do_not_stop_anything() {
        let mut app = app_with(sample());
        press(&mut app, KeyCode::Char('u'));
        app.apply(Msg::Updated(Err("демон не ответил вовремя".to_owned())));
        assert!(app.update.is_none());
        assert_eq!(app.notice.as_ref().unwrap().tone, Tone::Red);
        assert!(app.log.back().unwrap().text.contains("не ответил вовремя"));
        app.apply(Msg::Pinned(Err("узла «x» нет".to_owned())));
        assert!(app.notice.as_ref().unwrap().text.contains("узла «x» нет"));
        assert!(!app.quit);
    }

    #[test]
    fn a_failed_settings_save_is_reported() {
        let mut app = App::new(NOW);
        app.apply(Msg::Saved(Err("нет каталога\nдетали".to_owned())));
        assert_eq!(
            app.notice.as_ref().unwrap().text,
            "Не удалось сохранить вид: нет каталога"
        );
    }

    #[test]
    fn the_names_setting_flips_and_asks_to_be_saved() {
        let mut app = App::new(NOW);
        press(&mut app, KeyCode::Char('5'));
        app.setting_cursor = Setting::Names.row();
        assert_eq!(app.names, NameStyle::Country);
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            Some(Effect::SavePrefs(Prefs {
                names: NameStyle::AsIs,
                hidden: Vec::new(),
                colors: ColorMode::Auto,
            }))
        );
        assert_eq!(app.names, NameStyle::AsIs);
        assert_eq!(
            app.notice.as_ref().unwrap().text,
            "Значки в именах: как есть"
        );
    }

    #[test]
    fn pinning_a_dead_node_warns() {
        let mut app = app_with(sample());
        app.apply(Msg::Pinned(Ok(Pinned {
            node: Some("main/Германия 3".to_owned()),
        })));
        let notice = app.notice.as_ref().unwrap();
        assert_eq!(notice.tone, Tone::Yellow);
        assert!(notice.text.contains("не отвечает"));
        app.apply(Msg::Pinned(Ok(Pinned { node: None })));
        assert!(
            app.notice
                .as_ref()
                .unwrap()
                .text
                .contains("Закрепление снято")
        );
    }

    #[test]
    fn notices_expire() {
        let mut app = app_with(sample());
        app.apply(Msg::Pinned(Ok(Pinned { node: None })));
        app.set_now(NOW + NOTICE_SECS - 1);
        assert!(app.notice.is_some());
        app.set_now(NOW + NOTICE_SECS);
        assert!(app.notice.is_none());
    }

    #[test]
    fn an_error_stays_longer_and_goes_on_the_next_key_except_a_tab() {
        let mut app = app_with(sample());
        app.apply(Msg::Updated(Err("сбой".to_owned())));
        app.set_now(NOW + NOTICE_SECS);
        assert!(app.notice.is_some());
        press(&mut app, KeyCode::Char('2'));
        assert!(app.notice.is_some());
        press(&mut app, KeyCode::Down);
        assert!(app.notice.is_none());
        app.apply(Msg::Updated(Err("сбой".to_owned())));
        app.set_now(NOW + NOTICE_SECS + RESULT_SECS);
        assert!(app.notice.is_none());
    }

    #[test]
    fn a_regular_notice_is_not_cleared_by_a_key() {
        let mut app = app_with(sample());
        app.apply(Msg::Pinned(Ok(Pinned { node: None })));
        press(&mut app, KeyCode::Down);
        assert!(app.notice.is_some());
    }

    #[test]
    fn a_speed_timeout_gets_a_short_notice_and_the_journal_keeps_the_cause() {
        let mut app = app_with(sample());
        press(&mut app, KeyCode::Char('s'));
        app.apply(Msg::SpeedDone(Err(
            "соединение не вышло: отправка запроса: истёк общий срок запроса".to_owned(),
        )));
        assert_eq!(app.notice.as_ref().unwrap().text, SPEED_TIMEOUT_TEXT);
        assert_eq!(app.notice.as_ref().unwrap().tone, Tone::Red);
        assert_eq!(
            app.log.back().unwrap().text,
            "Тест скорости не удался: соединение не вышло: отправка запроса: истёк общий срок запроса"
        );
    }

    #[test]
    fn other_speed_errors_are_shown_as_they_are() {
        let mut app = app_with(sample());
        press(&mut app, KeyCode::Char('s'));
        app.apply(Msg::SpeedDone(Err(
            "сервер не прислал тела ответа".to_owned()
        )));
        assert_eq!(
            app.notice.as_ref().unwrap().text,
            "Тест скорости не удался: сервер не прислал тела ответа"
        );
    }

    #[test]
    fn a_warning_in_the_journal_has_no_level_prefix() {
        let mut app = App::new(NOW);
        app.apply(Msg::Event(Event::Warning {
            level: "warn".to_owned(),
            message: "медленно".to_owned(),
        }));
        let entry = app.log.back().unwrap();
        assert_eq!(entry.text, "медленно");
        assert_eq!(entry.tone, Tone::Yellow);
    }

    #[test]
    fn quit_keys() {
        let mut app = App::new(NOW);
        press(&mut app, KeyCode::Char('x'));
        assert!(!app.quit);
        press(&mut app, KeyCode::Char('q'));
        assert!(app.quit);

        let mut app = App::new(NOW);
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.quit);

        let mut app = App::new(NOW);
        press(&mut app, KeyCode::Char('/'));
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.quit);
    }

    #[test]
    fn help_opens_with_a_question_mark_and_closes_on_any_key() {
        let mut app = app_with(sample());
        press(&mut app, KeyCode::Char('?'));
        assert_eq!(app.input, InputMode::Help);
        assert_eq!(press(&mut app, KeyCode::Char('q')), None);
        assert_eq!(app.input, InputMode::Normal);
        assert!(!app.quit);
    }

    #[test]
    fn modified_and_released_keys_are_ignored() {
        let mut app = app_with(sample());
        app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::ALT));
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert!(!app.quit && app.update.is_none());
        let mut release = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE);
        release.kind = KeyEventKind::Release;
        app.handle_key(release);
        assert!(!app.quit);
    }

    #[test]
    fn the_log_is_a_ring_buffer_and_the_warnings_filter_keeps_them() {
        let mut app = App::new(NOW);
        for index in 0..LOG_CAP + 25 {
            app.apply(Msg::Event(Event::Warning {
                level: "warn".to_owned(),
                message: format!("запись {index}"),
            }));
        }
        assert_eq!(app.log.len(), LOG_CAP);
        assert!(app.log.front().unwrap().text.ends_with("запись 25"));
        app.apply(Msg::Event(Event::Hello {
            version: "0.1.0".to_owned(),
        }));
        assert_eq!(app.journal_entries().len(), LOG_CAP);
        app.filters.warnings = true;
        assert_eq!(app.journal_entries().len(), LOG_CAP - 1);
    }

    #[test]
    fn log_text_is_cleaned_and_bounded() {
        let mut app = App::new(NOW);
        app.apply(Msg::Event(Event::SubscriptionFailed {
            subscription: "main".to_owned(),
            error: format!("a\x1b[2Jb{}", "я".repeat(5_000)),
        }));
        let entry = app.log.back().unwrap();
        assert!(!entry.text.contains('\x1b'));
        assert_eq!(crate::term::display_width(&entry.text), TEXT_WIDTH);
        assert_eq!(entry.at, NOW);
    }

    #[test]
    fn events_become_log_lines_with_the_receive_time() {
        let mut app = App::new(NOW);
        app.apply(Msg::Event(Event::NodeChanged {
            from: Some("main/NL-1".to_owned()),
            to: None,
            reason: "сбой".to_owned(),
        }));
        let entry = app.log.back().unwrap();
        assert_eq!(entry.text, "узел: main/NL-1 → —: сбой");
        assert_eq!(entry.tone, Tone::Plain);
    }

    #[test]
    fn losing_the_daemon_keeps_the_data_and_is_logged_once() {
        let mut app = app_with(sample());
        assert_eq!(app.link, Link::Up);
        app.apply(Msg::Down {
            reason: "демон не запущен".to_owned(),
            retry_in: Duration::from_secs(2),
        });
        assert_eq!(
            app.link,
            Link::Down {
                reason: "демон не запущен".to_owned(),
                hint: None,
                retry_at: NOW + 2,
            }
        );
        assert_eq!(app.nodes.len(), 5);
        app.set_now(NOW + 3);
        app.apply(Msg::Down {
            reason: "демон не запущен".to_owned(),
            retry_in: Duration::from_secs(4),
        });
        assert_eq!(app.log.len(), 1);
        assert!(
            app.log[0]
                .text
                .starts_with("демон недоступен: демон не запущен")
        );
        app.apply(Msg::Connected);
        assert_eq!(app.link, Link::Up);
        app.apply(Msg::Down {
            reason: "обрыв".to_owned(),
            retry_in: Duration::from_secs(1),
        });
        assert_eq!(app.log.len(), 2);
    }

    #[test]
    fn a_two_line_error_keeps_the_hint_out_of_the_journal() {
        let mut app = app_with(sample());
        app.apply(Msg::Down {
            reason: "raycat не запущен\nЗапустите службу: sudo systemctl start raycat".to_owned(),
            retry_in: Duration::from_secs(2),
        });
        assert_eq!(
            app.link,
            Link::Down {
                reason: "raycat не запущен".to_owned(),
                hint: Some("Запустите службу: sudo systemctl start raycat".to_owned()),
                retry_at: NOW + 2,
            }
        );
        assert_eq!(
            app.log.back().unwrap().text,
            "демон недоступен: raycat не запущен"
        );
    }

    #[test]
    fn a_failed_action_shows_only_the_first_line() {
        let mut app = app_with(sample());
        let error = "raycat не запущен\nЗапустите службу: sudo systemctl start raycat";
        app.apply(Msg::Updated(Err(error.to_owned())));
        let text = "Не удалось обновить подписки: raycat не запущен";
        assert_eq!(app.log.back().unwrap().text, text);
        assert_eq!(app.notice.as_ref().unwrap().text, text);
        app.apply(Msg::Pinned(Err(error.to_owned())));
        assert_eq!(
            app.notice.as_ref().unwrap().text,
            "Не удалось изменить закрепление: raycat не запущен"
        );
    }

    #[test]
    fn a_snapshot_brings_the_link_up_and_remembers_the_time() {
        let mut app = App::new(NOW);
        assert_eq!(app.link, Link::Connecting);
        app.set_now(NOW + 5);
        app.apply(snapshot(sample()));
        assert_eq!(app.link, Link::Up);
        assert_eq!(app.status_at, NOW + 5);
    }

    #[test]
    fn speed_needs_two_snapshots_and_counts_bits_per_second() {
        let t0 = Instant::now();
        let mut app = App::new(NOW);
        app.apply(snapshot_at(metered("NL-1", 1_000, 2_000), t0));
        assert_eq!(app.speed(), None);
        app.apply(snapshot_at(
            metered("NL-1", 26_000, 252_000),
            t0 + Duration::from_secs(2),
        ));
        assert_eq!(
            app.speed(),
            Some(Speed {
                down: 1_000_000,
                up: 100_000,
            })
        );
    }

    #[test]
    fn speed_is_averaged_with_the_previous_one() {
        let t0 = Instant::now();
        let mut app = App::new(NOW);
        app.apply(snapshot_at(metered("NL-1", 1_000, 2_000), t0));
        app.apply(snapshot_at(
            metered("NL-1", 26_000, 252_000),
            t0 + Duration::from_secs(2),
        ));
        app.apply(snapshot_at(
            metered("NL-1", 26_000, 252_000),
            t0 + Duration::from_secs(4),
        ));
        assert_eq!(
            app.speed(),
            Some(Speed {
                down: 500_000,
                up: 50_000,
            })
        );
    }

    #[test]
    fn a_new_node_or_a_smaller_counter_starts_the_speed_over() {
        let t0 = Instant::now();
        let mut app = App::new(NOW);
        app.apply(snapshot_at(metered("NL-1", 1_000, 2_000), t0));
        app.apply(snapshot_at(
            metered("NL-1", 26_000, 252_000),
            t0 + Duration::from_secs(2),
        ));
        assert!(app.speed().is_some());
        app.apply(snapshot_at(
            metered("DE-2", 26_500, 252_500),
            t0 + Duration::from_secs(3),
        ));
        assert_eq!(app.speed(), None);
        app.apply(snapshot_at(
            metered("DE-2", 27_000, 253_000),
            t0 + Duration::from_secs(5),
        ));
        assert!(app.speed().is_some());
        app.apply(snapshot_at(
            metered("DE-2", 500, 1_000),
            t0 + Duration::from_secs(6),
        ));
        assert_eq!(app.speed(), None);
    }

    #[test]
    fn snapshots_at_the_same_moment_and_a_lost_daemon_leave_no_speed() {
        let t0 = Instant::now();
        let mut app = App::new(NOW);
        app.apply(snapshot_at(metered("NL-1", 1_000, 2_000), t0));
        app.apply(snapshot_at(metered("NL-1", 26_000, 252_000), t0));
        assert_eq!(app.speed(), None);
        app.apply(snapshot_at(
            metered("NL-1", 26_000, 252_000),
            t0 + Duration::from_secs(2),
        ));
        assert!(app.speed().is_some());
        app.apply(Msg::Down {
            reason: "обрыв связи".to_owned(),
            retry_in: Duration::from_secs(1),
        });
        assert_eq!(app.speed(), None);
    }

    #[test]
    fn sorting_by_latency_puts_dead_and_unchecked_nodes_last() {
        let mut nodes = sample();
        nodes[0].latency_ms = Some(90);
        nodes[1].latency_ms = Some(20);
        let mut app = nodes_app(nodes);
        press(&mut app, KeyCode::Char('o'));
        assert_eq!(app.filters.sort, SortBy::Latency);
        assert_eq!(
            visible_ids(&app),
            [
                "main/DE-2",
                "backup/FI-5",
                "main/NL-1",
                "main/Германия 3",
                "backup/NL-1"
            ]
        );
    }

    #[test]
    fn sorting_by_name_and_a_header_click_reverses_it() {
        let mut app = nodes_app(sample());
        press(&mut app, KeyCode::Char('o'));
        press(&mut app, KeyCode::Char('o'));
        assert_eq!(app.filters.sort, SortBy::Name);
        assert_eq!(
            visible_ids(&app),
            [
                "main/DE-2",
                "backup/FI-5",
                "main/NL-1",
                "backup/NL-1",
                "main/Германия 3"
            ]
        );
        app.click(Target::Sort(SortBy::Name), Instant::now());
        assert!(app.filters.descending);
        assert_eq!(visible_ids(&app)[0], "main/Германия 3");
        app.click(Target::Sort(SortBy::Status), Instant::now());
        assert_eq!(
            (app.filters.sort, app.filters.descending),
            (SortBy::Status, false)
        );
    }

    #[test]
    fn masks_hide_nodes_by_their_safe_name_and_are_saved() {
        let mut app = nodes_app(sample());
        press(&mut app, KeyCode::Char('h'));
        assert_eq!(app.input, InputMode::Masks);
        typed(&mut app, "FI*, Германия*");
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            Some(Effect::SavePrefs(Prefs {
                names: NameStyle::Country,
                hidden: vec!["FI*".to_owned(), "Германия*".to_owned()],
                colors: ColorMode::Auto,
            }))
        );
        assert_eq!(app.input, InputMode::Normal);
        assert_eq!(visible_ids(&app), ["main/NL-1", "main/DE-2", "backup/NL-1"]);
    }

    #[test]
    fn a_mask_hides_a_flagged_name_by_its_text() {
        let mut nodes = sample();
        nodes[1].name = "🇩🇪 Обход 1".to_owned();
        let mut app = nodes_app(nodes);
        press(&mut app, KeyCode::Char('h'));
        typed(&mut app, "Обход*");
        press(&mut app, KeyCode::Enter);
        let ids = visible_ids(&app);
        assert!(!ids.contains(&"main/DE-2"), "{ids:?}");
        assert_eq!(ids.len(), 4, "{ids:?}");
    }

    #[test]
    fn a_speed_test_runs_once_and_escape_cancels_it() {
        let mut app = nodes_app(sample());
        press(&mut app, KeyCode::Down);
        assert_eq!(
            press(&mut app, KeyCode::Char('t')),
            Some(Effect::SpeedTest(Some("main/DE-2".to_owned())))
        );
        assert!(app.speed.is_some());
        assert_eq!(press(&mut app, KeyCode::Char('t')), None);
        assert!(app.notice.as_ref().unwrap().text.contains("уже идёт"));
        assert_eq!(press(&mut app, KeyCode::Esc), Some(Effect::CancelSpeedTest));
        assert!(app.speed.is_none());
        assert!(!app.quit);
    }

    #[test]
    fn a_speed_result_is_summarized_in_the_journal() {
        let mut app = app_with(sample());
        assert_eq!(
            press(&mut app, KeyCode::Char('s')),
            Some(Effect::SpeedTest(None))
        );
        app.apply(Msg::SpeedProgress(Some(SpeedtestProgress {
            run: 1,
            runs: 2,
            percent: 40,
        })));
        let progress = app.speed.as_ref().unwrap().progress.as_ref().unwrap();
        assert_eq!(progress.percent, 40);
        app.apply(Msg::SpeedDone(Ok(SpeedtestResult {
            node: "main/NL-1".to_owned(),
            url: "https://speed.example.com/".to_owned(),
            runs: vec![SpeedtestRun {
                streams: 1,
                bytes: 1_000,
                seconds: 1.0,
                mbps: 12.5,
                ttfb_ms: 31,
            }],
            hint: None,
        })));
        assert!(app.speed.is_none());
        assert_eq!(
            app.log.back().unwrap().text,
            "Тест скорости «main/NL-1»: ↓ 12.5 Мбит/с, задержка 31 мс"
        );
    }

    #[test]
    fn x_excludes_the_node_only_after_a_choice_and_enter() {
        let mut app = nodes_app(sample());
        assert_eq!(
            press(&mut app, KeyCode::Char('x')),
            Some(Effect::LoadSettings)
        );
        assert!(app.exclude.is_none(), "диалог не открыт до свежих настроек");
        app.apply(Msg::Settings(Ok(deny_view(&[("main", &[])]))));
        let dialog = app.exclude.as_ref().unwrap();
        assert!(!dialog.remove);
        assert_eq!(dialog.choices, ["NL-1", "NL-1*"]);
        press(&mut app, KeyCode::Right);
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            Some(Effect::Check(deny_edit(
                "main",
                &["NL-1*"],
                "«main/NL-1» исключён маской «NL-1*»",
            )))
        );
        assert!(app.exclude.is_none());
        assert!(app.saving.is_some());
    }

    #[test]
    fn x_on_an_excluded_node_offers_to_remove_the_mask_that_excludes_it() {
        let mut app = nodes_app(sample());
        assert_eq!(
            press(&mut app, KeyCode::Char('x')),
            Some(Effect::LoadSettings)
        );
        app.apply(Msg::Settings(Ok(deny_view(&[("main", &["NL*"])]))));
        let dialog = app.exclude.as_ref().unwrap();
        assert!(dialog.remove);
        assert_eq!(dialog.choices, ["NL*"]);
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            Some(Effect::Check(deny_edit(
                "main",
                &[],
                "Исключение «main/NL-1» снято"
            )))
        );
    }

    #[test]
    fn x_on_an_excluded_node_without_a_mask_points_to_the_subscriptions_tab() {
        let mut app = nodes_app(sample());
        app.nodes[0].excluded = true;
        app.refilter();
        assert_eq!(
            press(&mut app, KeyCode::Char('x')),
            Some(Effect::LoadSettings)
        );
        app.apply(Msg::Settings(Ok(deny_view(&[]))));
        assert!(app.exclude.is_none());
        assert_eq!(
            app.notice.as_ref().unwrap().text,
            "Маска исключения не найдена: откройте «Подписки» (3), клавиша m, и проверьте deny"
        );
    }

    #[test]
    fn e_hides_the_excluded_nodes() {
        let mut app = nodes_app(sample());
        app.nodes[1].excluded = true;
        app.refilter();
        assert!(app.nodes[1].excluded);
        press(&mut app, KeyCode::Char('e'));
        assert!(!visible_ids(&app).contains(&"main/DE-2"));
        press(&mut app, KeyCode::Char('e'));
        assert!(visible_ids(&app).contains(&"main/DE-2"));
    }

    #[test]
    fn the_settings_answer_fills_the_exclusions() {
        let mut app = App::new(NOW);
        let view = raycat_proto::SettingsView {
            items: vec![raycat_proto::SettingItem {
                table: None,
                subscription: Some("main".to_owned()),
                key: "deny".to_owned(),
                value: raycat_proto::SettingValue::Texts(vec!["DE*".to_owned()]),
                source: "из файла".to_owned(),
            }],
        };
        app.apply(Msg::Settings(Ok(view)));
        assert_eq!(app.deny, [("main".to_owned(), vec!["DE*".to_owned()])]);
    }

    fn text(value: &str) -> SettingValue {
        SettingValue::Text(value.to_owned())
    }

    fn change(table: &str, key: &str, value: SettingValue) -> SettingChange {
        SettingChange {
            table: Some(table.to_owned()),
            subscription: None,
            key: key.to_owned(),
            value,
        }
    }

    fn item_of(table: &str, key: &str, value: SettingValue, source: &str) -> SettingItem {
        SettingItem {
            table: Some(table.to_owned()),
            subscription: None,
            key: key.to_owned(),
            value,
            source: source.to_owned(),
        }
    }

    /// Ответ `GET /v1/settings`: без `kill_switch` демон в режиме прокси.
    fn settings_view(kill_switch: bool) -> SettingsView {
        let mut items = vec![
            item_of(
                "routing",
                "ru_direct",
                SettingValue::Bool(false),
                "по умолчанию",
            ),
            item_of("selection", "check_interval", text("30s"), "по умолчанию"),
            item_of("selection", "failures", SettingValue::Number(3), "из файла"),
            item_of("selection", "switch_gain", text("150ms"), "по умолчанию"),
            item_of("selection", "return_delay", text("5m"), "по умолчанию"),
            item_of(
                "selection",
                "prefer_speed",
                SettingValue::Bool(true),
                "по умолчанию",
            ),
            item_of("selection", "speed_ttl", text("6h"), "по умолчанию"),
            item_of(
                "xray",
                "xhttp_connections",
                text(XHTTP_PROVIDER),
                "по умолчанию",
            ),
            item_of("log", "level", text("info"), "из файла"),
        ];
        if kill_switch {
            items.push(item_of(
                "mode",
                "kill_switch",
                SettingValue::Bool(true),
                "по умолчанию",
            ));
        }
        SettingsView { items }
    }

    fn reloaded(xray_restart: bool) -> Reloaded {
        Reloaded {
            changed: true,
            xray_restart,
            restart_required: Vec::new(),
        }
    }

    fn empty_view() -> SettingsView {
        SettingsView { items: Vec::new() }
    }

    fn mask_item(subscription: &str, key: &str, masks: &[&str]) -> SettingItem {
        SettingItem {
            table: None,
            subscription: Some(subscription.to_owned()),
            key: key.to_owned(),
            value: SettingValue::Texts(masks.iter().map(|mask| (*mask).to_owned()).collect()),
            source: "из файла".to_owned(),
        }
    }

    fn deny_view(entries: &[(&str, &[&str])]) -> SettingsView {
        SettingsView {
            items: entries
                .iter()
                .map(|(subscription, masks)| mask_item(subscription, "deny", masks))
                .collect(),
        }
    }

    fn masks_view(
        subscription: &str,
        allow: &[&str],
        deny: &[&str],
        priority: &[&str],
    ) -> SettingsView {
        SettingsView {
            items: vec![
                mask_item(subscription, "allow", allow),
                mask_item(subscription, "deny", deny),
                mask_item(subscription, "priority", priority),
            ],
        }
    }

    fn deny_edit(subscription: &str, masks: &[&str], done: &str) -> Edit {
        Edit {
            changes: vec![SettingChange {
                table: None,
                subscription: Some(subscription.to_owned()),
                key: "deny".to_owned(),
                value: SettingValue::Texts(masks.iter().map(|mask| (*mask).to_owned()).collect()),
            }],
            done: done.to_owned(),
            row: None,
            warn: None,
        }
    }

    /// Вкладка «Настройки» с ответом демона.
    fn settings_app(kill_switch: bool) -> App {
        let mut app = App::new(NOW);
        app.apply(Msg::Settings(Ok(settings_view(kill_switch))));
        press(&mut app, KeyCode::Char('5'));
        app
    }

    fn checked_edit(effect: Option<Effect>) -> Edit {
        match effect {
            Some(Effect::Check(edit)) => edit,
            other => panic!("ожидалась проверка изменения, пришло {other:?}"),
        }
    }

    #[test]
    fn a_switch_is_checked_and_saved_when_nothing_needs_a_question() {
        let mut app = settings_app(true);
        let edit = checked_edit(press(&mut app, KeyCode::Enter));
        assert_eq!(
            edit.changes,
            [change("routing", "ru_direct", SettingValue::Bool(true))]
        );
        assert_eq!(edit.row, Some(Setting::RuDirect.row()));
        assert_eq!(edit.done, "Россия напрямую: вкл");
        let saved = app.apply(Msg::Checked {
            edit: edit.clone(),
            result: Ok(reloaded(false)),
        });
        assert_eq!(saved, Some(Effect::Apply(edit)));
        assert!(app.confirm.is_none());
        assert!(app.saving.is_some());
    }

    #[test]
    fn switching_the_kill_switch_off_asks_and_enter_saves_it() {
        let mut app = settings_app(true);
        app.setting_cursor = Setting::KillSwitch.row();
        let edit = checked_edit(press(&mut app, KeyCode::Enter));
        let asked = app.apply(Msg::Checked {
            edit: edit.clone(),
            result: Ok(reloaded(false)),
        });
        assert!(asked.is_none());
        let confirm = app.confirm.as_ref().unwrap();
        assert!(
            confirm.question.contains("трафик пойдёт мимо VPN"),
            "{}",
            confirm.question
        );
        assert!(app.saving.is_none());
        assert_eq!(press(&mut app, KeyCode::Char('q')), None);
        assert!(!app.quit, "пока ждут ответа, q не выходит");
        assert_eq!(press(&mut app, KeyCode::Enter), Some(Effect::Apply(edit)));
        assert!(app.confirm.is_none());
        assert!(app.saving.is_some());
    }

    #[test]
    fn a_restart_of_xray_is_asked_and_escape_cancels_it() {
        let mut app = settings_app(true);
        let edit = checked_edit(press(&mut app, KeyCode::Enter));
        let asked = app.apply(Msg::Checked {
            edit,
            result: Ok(reloaded(true)),
        });
        assert!(asked.is_none());
        let question = app.confirm.as_ref().map(|confirm| confirm.question.clone());
        assert!(question.is_some_and(|text| text.contains("связь прервётся")));
        assert_eq!(press(&mut app, KeyCode::Esc), None);
        assert!(app.confirm.is_none());
        assert!(app.saving.is_none());
        assert!(app.notice.as_ref().unwrap().text.contains("отменено"));
    }

    #[test]
    fn a_number_field_refuses_text_and_then_checks_the_number() {
        let mut app = settings_app(true);
        app.setting_cursor = Setting::Failures.row();
        assert_eq!(press(&mut app, KeyCode::Enter), None);
        assert_eq!(app.input, InputMode::Field);
        assert_eq!(app.field.text(), "3");
        press(&mut app, KeyCode::Backspace);
        typed(&mut app, "x");
        assert_eq!(press(&mut app, KeyCode::Enter), None);
        assert_eq!(app.input, InputMode::Field, "поле остаётся открытым");
        let error = app.setting_error.clone().unwrap();
        assert_eq!(error.0, Setting::Failures.row());
        assert!(error.1.contains("целое число"), "{}", error.1);
        press(&mut app, KeyCode::Backspace);
        typed(&mut app, "5");
        let edit = checked_edit(press(&mut app, KeyCode::Enter));
        assert_eq!(
            edit.changes,
            [change("selection", "failures", SettingValue::Number(5))]
        );
        assert_eq!(app.input, InputMode::Normal);
    }

    #[test]
    fn escape_leaves_the_field_and_keeps_the_value() {
        let mut app = settings_app(true);
        app.setting_cursor = Setting::CheckInterval.row();
        press(&mut app, KeyCode::Enter);
        typed(&mut app, "9");
        assert_eq!(press(&mut app, KeyCode::Esc), None);
        assert_eq!(app.input, InputMode::Normal);
        assert_eq!(app.shown(Setting::CheckInterval).value, "30s");
        assert!(app.saving.is_none());
    }

    #[test]
    fn the_connections_field_takes_a_number_or_the_provider_choice() {
        let mut app = settings_app(true);
        app.setting_cursor = Setting::Xhttp.row();
        assert_eq!(press(&mut app, KeyCode::Enter), None);
        assert_eq!(app.field.text(), "как у провайдера");
        let edit = checked_edit(press(&mut app, KeyCode::Enter));
        assert_eq!(
            edit.changes,
            [change("xray", "xhttp_connections", text(XHTTP_PROVIDER))]
        );
        app.apply(Msg::Checked {
            edit,
            result: Err("тест".to_owned()),
        });
        press(&mut app, KeyCode::Enter);
        app.field = LineEdit::new("4");
        let edit = checked_edit(press(&mut app, KeyCode::Enter));
        assert_eq!(
            edit.changes,
            [change("xray", "xhttp_connections", SettingValue::Number(4))]
        );
    }

    #[test]
    fn the_log_level_steps_through_four_levels_and_a_click_picks_one() {
        let mut app = settings_app(true);
        app.setting_cursor = Setting::LogLevel.row();
        let edit = checked_edit(press(&mut app, KeyCode::Enter));
        assert_eq!(edit.changes, [change("log", "level", text("debug"))]);
        app.saving = None;
        let picked = app.click(Target::SettingLevel("warn"), Instant::now());
        let edit = checked_edit(picked);
        assert_eq!(edit.changes, [change("log", "level", text("warn"))]);
    }

    #[test]
    fn a_saved_setting_updates_the_form_and_says_what_happened() {
        let mut app = settings_app(true);
        let edit = checked_edit(press(&mut app, KeyCode::Enter));
        let mut view = settings_view(true);
        view.items[0].value = SettingValue::Bool(true);
        let reloaded = Reloaded {
            changed: true,
            xray_restart: true,
            restart_required: vec!["mode.listen".to_owned()],
        };
        app.apply(Msg::Applied {
            edit,
            result: Ok(ApplyOutcome {
                reloaded,
                view: Ok(view),
            }),
        });
        assert!(app.saving.is_none());
        assert_eq!(app.shown(Setting::RuDirect).value, "вкл");
        let notice = app.notice.as_ref().unwrap();
        assert!(
            notice.text.starts_with("Россия напрямую: вкл"),
            "{}",
            notice.text
        );
        assert!(notice.text.contains("связь прервалась"), "{}", notice.text);
        assert!(
            notice.text.contains("после перезапуска: mode.listen"),
            "{}",
            notice.text
        );
        assert!(
            notice.text.contains("sudo systemctl restart raycat"),
            "{}",
            notice.text
        );
        assert_eq!(notice.tone, Tone::Yellow);
    }

    #[test]
    fn a_change_saved_but_not_applied_is_said_at_its_row() {
        let mut app = settings_app(true);
        let edit = checked_edit(press(&mut app, KeyCode::Enter));
        let failure = "сохранено, но не применено: плохо\nподробности".to_owned();
        app.apply(Msg::Applied {
            edit,
            result: Err(failure),
        });
        assert!(app.saving.is_none());
        let (row, text) = app.setting_error.clone().unwrap();
        assert_eq!(row, Setting::RuDirect.row());
        assert_eq!(text, "сохранено, но не применено: плохо — подробности");
        let notice = app.notice.as_ref().unwrap();
        assert!(notice.text.starts_with("сохранено, но не применено: плохо"));
        assert_eq!(notice.tone, Tone::Red);
    }

    #[test]
    fn a_saved_change_reports_success_when_only_the_refresh_failed() {
        let mut app = settings_app(true);
        let edit = checked_edit(press(&mut app, KeyCode::Enter));
        app.settings_state = SettingsState::Failed("прошлая ошибка".to_owned());
        app.apply(Msg::Applied {
            edit,
            result: Ok(ApplyOutcome {
                reloaded: reloaded(false),
                view: Err("демон не ответил\nдетали".to_owned()),
            }),
        });
        assert!(app.saving.is_none());
        assert_eq!(app.settings_state, SettingsState::Ready);
        let notice = app.notice.as_ref().unwrap();
        assert_eq!(notice.tone, Tone::Yellow);
        assert!(
            notice.text.contains("Россия напрямую: вкл"),
            "{}",
            notice.text
        );
        assert!(
            notice.text.contains("свежие настройки не загрузились"),
            "{}",
            notice.text
        );
        assert!(notice.text.contains("r — обновить"), "{}", notice.text);
        assert!(!notice.text.contains("детали"), "{}", notice.text);
        assert!(
            app.log
                .iter()
                .any(|entry| entry.text == notice.text && entry.tone == Tone::Yellow),
            "предупреждение должно попасть в журнал"
        );
    }

    #[test]
    fn fresh_settings_clear_stale_errors_and_a_successful_apply_resets_state() {
        let mut app = settings_app(true);
        app.setting_error = Some((Setting::Failures.row(), "старое".to_owned()));
        app.apply(Msg::Settings(Ok(settings_view(true))));
        assert!(app.setting_error.is_none());
        assert_eq!(app.settings_state, SettingsState::Ready);

        let edit = checked_edit(press(&mut app, KeyCode::Enter));
        app.settings_state = SettingsState::Failed("прошлая ошибка".to_owned());
        app.setting_error = Some((Setting::RuDirect.row(), "старое".to_owned()));
        app.apply(Msg::Applied {
            edit,
            result: Ok(ApplyOutcome {
                reloaded: reloaded(false),
                view: Ok(settings_view(true)),
            }),
        });
        assert_eq!(app.settings_state, SettingsState::Ready);
        assert!(app.setting_error.is_none());
        assert!(app.saving.is_none());
    }

    #[test]
    fn a_refused_check_is_shown_and_the_next_try_works() {
        let mut app = settings_app(true);
        let edit = checked_edit(press(&mut app, KeyCode::Enter));
        let reason = "файл настроек только для чтения: /etc/raycat/config.toml".to_owned();
        app.apply(Msg::Checked {
            edit,
            result: Err(reason),
        });
        assert!(app.saving.is_none());
        assert!(
            app.notice
                .as_ref()
                .unwrap()
                .text
                .contains("только для чтения")
        );
        assert!(matches!(
            press(&mut app, KeyCode::Enter),
            Some(Effect::Check(_))
        ));
    }

    #[test]
    fn a_second_change_waits_while_the_first_one_is_saved() {
        let mut app = settings_app(true);
        assert!(matches!(
            press(&mut app, KeyCode::Enter),
            Some(Effect::Check(_))
        ));
        assert_eq!(press(&mut app, KeyCode::Enter), None);
        assert!(
            app.notice
                .as_ref()
                .unwrap()
                .text
                .contains("уже сохраняются")
        );
    }

    #[test]
    fn without_the_daemon_or_outside_the_gateway_a_row_says_why() {
        let mut app = App::new(NOW);
        press(&mut app, KeyCode::Char('5'));
        assert_eq!(press(&mut app, KeyCode::Enter), None);
        assert!(
            app.notice
                .as_ref()
                .unwrap()
                .text
                .contains("ещё не получены")
        );
        assert_eq!(app.shown(Setting::RuDirect).source, "загрузка");

        let mut proxy = settings_app(false);
        proxy.setting_cursor = Setting::KillSwitch.row();
        assert_eq!(press(&mut proxy, KeyCode::Enter), None);
        let text = &proxy.notice.as_ref().unwrap().text;
        assert!(text.contains("только в режиме шлюза"), "{text}");
        assert!(!proxy.shown(Setting::KillSwitch).enabled);
    }

    #[test]
    fn the_colors_row_cycles_the_palette_and_saves_it() {
        let mut app = App::new(NOW);
        app.color_allowed = true;
        app.color_auto = Colors::Ansi16;
        app.color_depth = Colors::Ansi16;
        press(&mut app, KeyCode::Char('5'));
        app.setting_cursor = Setting::Colors.row();
        assert_eq!(app.shown(Setting::Colors).value, "авто");
        assert_eq!(app.color_depth, Colors::Ansi16);

        for (mode, depth) in [
            (ColorMode::Ansi16, Colors::Ansi16),
            (ColorMode::Ansi256, Colors::Ansi256),
            (ColorMode::None, Colors::None),
            (ColorMode::Auto, Colors::Ansi16),
        ] {
            let effect = press(&mut app, KeyCode::Char(' '));
            assert_eq!(
                effect,
                Some(Effect::SavePrefs(Prefs {
                    colors: mode,
                    ..Prefs::default()
                }))
            );
            assert_eq!(app.color_mode, mode);
            assert_eq!(app.color_depth, depth);
        }

        app.color_allowed = false;
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(app.color_depth, Colors::None, "NO_COLOR сильнее настройки");
        assert_eq!(app.shown(Setting::Colors).value, "без цвета");
    }

    #[test]
    fn the_names_row_saves_only_the_view_preference() {
        let mut app = settings_app(true);
        app.setting_cursor = Setting::Names.row();
        assert!(matches!(
            press(&mut app, KeyCode::Char(' ')),
            Some(Effect::SavePrefs(_))
        ));
        assert_eq!(app.shown(Setting::Names).source, "вид TUI");
    }

    #[test]
    fn the_speed_history_never_grows_past_its_limit() {
        let mut app = App::new(NOW);
        for bits in 0..170_u64 {
            app.push_speed(Speed {
                down: bits,
                up: bits,
            });
        }
        assert_eq!(app.speeds.len(), SPEED_POINTS);
        assert_eq!(app.speeds.front().map(|speed| speed.down), Some(50));
    }

    #[test]
    fn the_default_texts_match_what_the_config_uses_without_settings() {
        use raycat_config::{Config, Env, LogLevel, Mode, format_duration};

        let sub = "[[subscription]]\nname = \"основная\"\nurl = \"https://sub.example.com/api/sub/AbCdEfGh1234\"\napp = \"happ\"\nplatform = \"windows\"\n";
        let env = Env::new();
        let config = Config::from_toml_str(sub, &env).unwrap();
        let gateway =
            Config::from_toml_str(&format!("{sub}\n[mode]\ntype = \"gateway\"\n"), &env).unwrap();
        let kill_switch = match gateway.mode {
            Mode::Gateway { kill_switch, .. } => kill_switch,
            Mode::Proxy { .. } => panic!("режим шлюза не разобран"),
        };
        let xhttp = config.xray.xhttp_connections.map_or_else(
            || SettingValue::Text(XHTTP_PROVIDER.to_owned()),
            |count| SettingValue::Number(i64::from(count)),
        );
        let level = match config.log.level {
            LogLevel::Error => "error",
            LogLevel::Warn => "warn",
            LogLevel::Info => "info",
            LogLevel::Debug => "debug",
        };
        let actual = [
            (
                Setting::RuDirect,
                value_text(
                    &SettingValue::Bool(config.routing.ru_direct),
                    Setting::RuDirect,
                ),
            ),
            (
                Setting::KillSwitch,
                value_text(&SettingValue::Bool(kill_switch), Setting::KillSwitch),
            ),
            (
                Setting::CheckInterval,
                format_duration(config.selection.check_interval),
            ),
            (Setting::Failures, config.selection.failures.to_string()),
            (
                Setting::SwitchGain,
                format_duration(config.selection.switch_gain),
            ),
            (
                Setting::ReturnDelay,
                format_duration(config.selection.return_delay),
            ),
            (
                Setting::PreferSpeed,
                value_text(
                    &SettingValue::Bool(config.selection.prefer_speed),
                    Setting::PreferSpeed,
                ),
            ),
            (
                Setting::SpeedTtl,
                format_duration(config.selection.speed_ttl),
            ),
            (Setting::Xhttp, value_text(&xhttp, Setting::Xhttp)),
            (Setting::LogLevel, level.to_owned()),
            (Setting::Names, names_label(NameStyle::default()).to_owned()),
            (Setting::Colors, ColorMode::default().label().to_owned()),
        ];
        for (setting, text) in actual {
            assert_eq!(setting.default_text(), text, "{setting:?}");
        }
    }

    #[test]
    fn a_short_screen_scrolls_the_settings_to_the_cursor() {
        let mut app = settings_app(true);
        press(&mut app, KeyCode::End);
        assert_eq!(app.setting_cursor, Setting::ALL.len() - 1);
        app.keep_setting_visible(3);
        assert_eq!(app.setting_offset, Setting::ALL.len() - 3);
        press(&mut app, KeyCode::Home);
        app.keep_setting_visible(3);
        assert_eq!(app.setting_offset, 0);
    }

    #[test]
    fn an_exclusion_that_restarts_xray_is_asked_before_it_is_saved() {
        let mut app = nodes_app(sample());
        press(&mut app, KeyCode::Char('x'));
        app.apply(Msg::Settings(Ok(deny_view(&[]))));
        let edit = checked_edit(press(&mut app, KeyCode::Enter));
        let asked = app.apply(Msg::Checked {
            edit,
            result: Ok(reloaded(true)),
        });
        assert!(asked.is_none());
        assert!(app.confirm.is_some());
        let applied = press(&mut app, KeyCode::Enter);
        let expected = deny_edit("main", &["NL-1"], "«main/NL-1» исключён маской «NL-1»");
        assert_eq!(applied, Some(Effect::Apply(expected)));
    }

    #[test]
    fn an_exclusion_without_a_restart_is_saved_at_once_and_its_mask_applies() {
        let mut app = nodes_app(sample());
        press(&mut app, KeyCode::Char('x'));
        app.apply(Msg::Settings(Ok(deny_view(&[]))));
        let edit = checked_edit(press(&mut app, KeyCode::Enter));
        let saved = app.apply(Msg::Checked {
            edit: edit.clone(),
            result: Ok(reloaded(false)),
        });
        assert_eq!(saved, Some(Effect::Apply(edit.clone())));
        let view = SettingsView {
            items: vec![SettingItem {
                table: None,
                subscription: Some("main".to_owned()),
                key: "deny".to_owned(),
                value: SettingValue::Texts(vec!["NL-1".to_owned()]),
                source: "из файла".to_owned(),
            }],
        };
        app.apply(Msg::Applied {
            edit,
            result: Ok(ApplyOutcome {
                reloaded: reloaded(false),
                view: Ok(view),
            }),
        });
        assert_eq!(app.deny, [("main".to_owned(), vec!["NL-1".to_owned()])]);
        assert!(app.saving.is_none());
    }

    #[test]
    fn m_edits_the_masks_of_the_selected_subscription_and_tab_switches_the_list() {
        let mut app = app_with(sample());
        press(&mut app, KeyCode::Char('3'));
        assert_eq!(
            press(&mut app, KeyCode::Char('m')),
            Some(Effect::LoadSettings)
        );
        assert!(
            app.sub_edit.is_none(),
            "диалог не открыт до свежих настроек"
        );
        app.apply(Msg::Settings(Ok(masks_view("main", &["DE*"], &[], &[]))));
        assert_eq!(app.input, InputMode::SubMasks);
        let edit = app.sub_edit.as_ref().unwrap();
        assert_eq!(edit.subscription, "main");
        assert_eq!(edit.kind, ListKind::Allow);
        assert_eq!(edit.text.text(), "DE*");
        press(&mut app, KeyCode::Tab);
        let edit = app.sub_edit.as_ref().unwrap();
        assert_eq!(edit.kind, ListKind::Deny);
        assert_eq!(edit.text.text(), "");
    }

    #[test]
    fn enter_checks_the_masks_and_escape_drops_them() {
        let mut app = app_with(sample());
        press(&mut app, KeyCode::Char('3'));
        press(&mut app, KeyCode::Char('m'));
        app.apply(Msg::Settings(Ok(empty_view())));
        typed(&mut app, "NL*");
        let Some(Effect::Check(edit)) = press(&mut app, KeyCode::Enter) else {
            panic!("ожидалась проверка масок");
        };
        let expected = SettingChange {
            table: None,
            subscription: Some("main".to_owned()),
            key: "allow".to_owned(),
            value: SettingValue::Texts(vec!["NL*".to_owned()]),
        };
        assert_eq!(edit.changes, [expected]);
        assert_eq!(app.input, InputMode::Normal);
        assert!(app.sub_edit.is_none());

        app.saving = None;
        press(&mut app, KeyCode::Char('m'));
        app.apply(Msg::Settings(Ok(empty_view())));
        assert_eq!(press(&mut app, KeyCode::Esc), None);
        assert_eq!(app.input, InputMode::Normal);
        assert!(app.notice.as_ref().unwrap().text.contains("не изменены"));
    }

    #[test]
    fn the_brackets_move_a_subscription_one_place_and_say_when_it_cannot() {
        let mut app = app_with(sample());
        press(&mut app, KeyCode::Char('3'));
        assert_eq!(press(&mut app, KeyCode::Char('[')), None);
        assert!(app.notice.as_ref().unwrap().text.contains("уже первая"));
        let Some(Effect::Check(edit)) = press(&mut app, KeyCode::Char(']')) else {
            panic!("ожидалась проверка перестановки");
        };
        let expected = SettingChange {
            table: None,
            subscription: Some("main".to_owned()),
            key: "position".to_owned(),
            value: SettingValue::Number(1),
        };
        assert_eq!(edit.changes, [expected]);
        assert_eq!(app.sub_cursor, 0, "курсор ждёт успешного сохранения");
        let applied = app.apply(Msg::Checked {
            edit: edit.clone(),
            result: Ok(reloaded(false)),
        });
        assert_eq!(applied, Some(Effect::Apply(edit.clone())));
        assert_eq!(app.sub_cursor, 0);
        app.apply(Msg::Applied {
            edit,
            result: Ok(ApplyOutcome {
                reloaded: reloaded(false),
                view: Ok(empty_view()),
            }),
        });
        assert_eq!(app.sub_cursor, 1);
        assert!(app.saving.is_none());
    }

    #[test]
    fn a_subscription_move_cursor_waits_and_restores_on_cancel_or_failure() {
        let mut app = app_with(sample());
        press(&mut app, KeyCode::Char('3'));
        let Some(Effect::Check(edit)) = press(&mut app, KeyCode::Char(']')) else {
            panic!("ожидалась проверка перестановки");
        };
        let asked = app.apply(Msg::Checked {
            edit: edit.clone(),
            result: Ok(reloaded(true)),
        });
        assert!(asked.is_none());
        assert!(app.confirm.is_some());
        press(&mut app, KeyCode::Esc);
        assert!(app.confirm.is_none());
        assert_eq!(app.sub_cursor, 0, "отмена подтверждения не двигает курсор");

        let Some(Effect::Check(edit)) = press(&mut app, KeyCode::Char(']')) else {
            panic!("ожидалась проверка перестановки");
        };
        app.apply(Msg::Checked {
            edit: edit.clone(),
            result: Ok(reloaded(false)),
        });
        app.apply(Msg::Applied {
            edit,
            result: Err("файл только для чтения".to_owned()),
        });
        assert_eq!(app.sub_cursor, 0, "ошибка сохранения не двигает курсор");
    }

    fn added_reload() -> Reloaded {
        Reloaded {
            changed: false,
            xray_restart: false,
            restart_required: vec!["subscription (состав)".to_owned()],
        }
    }

    #[test]
    fn a_subscription_is_added_from_the_form_with_a_hidden_url() {
        let mut app = app_with(sample());
        press(&mut app, KeyCode::Char('3'));
        assert_eq!(press(&mut app, KeyCode::Char('n')), None);
        assert_eq!(app.input, InputMode::SubForm);
        let form = app.sub_form.as_ref().unwrap();
        assert_eq!(form.name.text(), "3");
        assert_eq!(form.focus, 0);
        assert!(form.editing.is_none());

        press(&mut app, KeyCode::Tab);
        typed(&mut app, "https://new.example.com/secret1234");
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Tab);
        let effect = press(&mut app, KeyCode::Enter);
        assert_eq!(
            effect,
            Some(Effect::Subscription(SubscriptionAction::Add {
                name: "3".to_owned(),
                url: "https://new.example.com/secret1234".to_owned(),
                app: "incy".to_owned(),
                platform: "android".to_owned(),
            }))
        );
        assert!(app.saving.is_some());
        let done = app.apply(Msg::Subscription(Ok(added_reload())));
        assert!(done.is_none());
        assert_eq!(app.input, InputMode::Normal);
        assert!(app.sub_form.is_none());
        assert!(app.saving.is_none());
        let notice = &app.notice.as_ref().unwrap().text;
        assert!(notice.contains("Подписка добавлена"), "{notice}");
        assert!(notice.contains("перезапуска"), "{notice}");
    }

    #[test]
    fn a_subscription_form_checks_empty_fields_and_keeps_the_draft_on_error() {
        let mut app = app_with(sample());
        press(&mut app, KeyCode::Char('3'));
        press(&mut app, KeyCode::Char('n'));
        press(&mut app, KeyCode::Tab);
        assert_eq!(press(&mut app, KeyCode::Enter), None);
        let form = app.sub_form.as_ref().unwrap();
        assert_eq!(form.error.as_deref(), Some("Введите ссылку подписки"));
        assert!(app.saving.is_none());

        typed(&mut app, "https://new.example.com/secret1234");
        let effect = press(&mut app, KeyCode::Enter);
        assert!(matches!(effect, Some(Effect::Subscription(_))));
        app.apply(Msg::Subscription(Err("ссылка не подходит".to_owned())));
        assert!(app.saving.is_none());
        let form = app.sub_form.as_ref().unwrap();
        assert_eq!(form.error.as_deref(), Some("ссылка не подходит"));
        assert_eq!(app.input, InputMode::SubForm);
    }

    #[test]
    fn editing_a_subscription_sends_only_the_changed_fields() {
        let mut app = app_with(sample());
        press(&mut app, KeyCode::Char('3'));
        press(&mut app, KeyCode::Char('e'));
        let form = app.sub_form.as_ref().unwrap();
        assert_eq!(form.editing.as_deref(), Some("main"));
        assert_eq!(form.name.text(), "main");
        assert_eq!(form.focus, 1);
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.sub_form.as_ref().unwrap().focus, 2);
        press(&mut app, KeyCode::Right);
        let effect = press(&mut app, KeyCode::Enter);
        assert_eq!(
            effect,
            Some(Effect::Subscription(SubscriptionAction::Edit {
                name: "main".to_owned(),
                url: None,
                app: "incy".to_owned(),
                platform: "android".to_owned(),
            }))
        );

        app.saving = None;
        app.input = InputMode::Normal;
        app.sub_form = None;
        press(&mut app, KeyCode::Char('e'));
        typed(&mut app, "https://new.example.com/secret1234");
        let effect = press(&mut app, KeyCode::Enter);
        assert_eq!(
            effect,
            Some(Effect::Subscription(SubscriptionAction::Edit {
                name: "main".to_owned(),
                url: Some("https://new.example.com/secret1234".to_owned()),
                app: "happ".to_owned(),
                platform: "windows".to_owned(),
            }))
        );
    }

    #[test]
    fn deleting_a_subscription_asks_for_confirmation_first() {
        let mut app = app_with(sample());
        press(&mut app, KeyCode::Char('3'));
        assert_eq!(press(&mut app, KeyCode::Char('d')), None);
        let confirm = app.confirm.as_ref().unwrap();
        assert!(confirm.question.contains("Удалить подписку «main»"));
        assert!(matches!(
            &confirm.kind,
            ConfirmKind::DeleteSubscription(name) if name == "main"
        ));
        assert_eq!(press(&mut app, KeyCode::Esc), None);
        assert!(app.confirm.is_none());
        assert!(app.saving.is_none());

        press(&mut app, KeyCode::Char('d'));
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            Some(Effect::Subscription(SubscriptionAction::Remove {
                name: "main".to_owned(),
            }))
        );
        assert!(app.saving.is_some());
        app.apply(Msg::Subscription(Err(
            "нужна хотя бы одна подписка".to_owned()
        )));
        assert!(app.saving.is_none());
        assert!(
            app.notice
                .as_ref()
                .unwrap()
                .text
                .contains("Не удалось изменить подписку")
        );
    }

    fn open_rules_app(rules: Vec<RoutingRuleSpec>) -> App {
        let mut app = settings_app(true);
        app.setting_cursor = Setting::Rules.row();
        assert_eq!(press(&mut app, KeyCode::Enter), Some(Effect::LoadRouting));
        app.apply(Msg::RoutingRules(Ok(RoutingRules { rules })));
        assert_eq!(app.input, InputMode::Rules);
        app
    }

    fn rule(action: &str, domains: &[&str], ips: &[&str]) -> RoutingRuleSpec {
        RoutingRuleSpec {
            action: action.to_owned(),
            domains: domains.iter().map(|item| (*item).to_owned()).collect(),
            ips: ips.iter().map(|item| (*item).to_owned()).collect(),
        }
    }

    #[test]
    fn routing_rules_are_edited_deleted_and_reordered_live() {
        let mut app = open_rules_app(vec![rule("direct", &["example.com"], &[])]);

        assert_eq!(press(&mut app, KeyCode::Char('a')), None);
        assert_eq!(app.input, InputMode::RuleForm);
        typed(&mut app, "example.net, *.example.org");
        press(&mut app, KeyCode::Tab);
        typed(&mut app, "10.0.0.0/8");
        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Right);
        let effect = press(&mut app, KeyCode::Enter);
        assert_eq!(
            effect,
            Some(Effect::SetRoutingRules(RoutingRules {
                rules: vec![
                    rule("direct", &["example.com"], &[]),
                    rule("proxy", &["example.net", "*.example.org"], &["10.0.0.0/8"]),
                ],
            }))
        );
        assert!(app.saving.is_some());
        app.apply(Msg::RoutingDone(Ok(reloaded(true))));
        assert!(app.saving.is_none());
        assert_eq!(app.input, InputMode::Rules);
        assert!(app.rule_form.is_none());
        assert_eq!(app.rules.as_ref().unwrap().rules.len(), 2);
        let notice = &app.notice.as_ref().unwrap().text;
        assert!(notice.contains("Правило добавлено"), "{notice}");
        assert!(notice.contains("xray перезапущен"), "{notice}");

        assert_eq!(press(&mut app, KeyCode::Char('[')), None);
        assert!(app.notice.as_ref().unwrap().text.contains("уже первое"));
        press(&mut app, KeyCode::Down);
        let effect = press(&mut app, KeyCode::Char('['));
        assert_eq!(
            effect,
            Some(Effect::SetRoutingRules(RoutingRules {
                rules: vec![
                    rule("proxy", &["example.net", "*.example.org"], &["10.0.0.0/8"]),
                    rule("direct", &["example.com"], &[]),
                ],
            }))
        );
        assert_eq!(app.rules_cursor, 1, "курсор ждёт успешного сохранения");
        app.apply(Msg::RoutingDone(Ok(reloaded(false))));
        assert_eq!(app.rules_cursor, 0);
        assert_eq!(app.rules.as_ref().unwrap().rules[0].action, "proxy");
        let notice = &app.notice.as_ref().unwrap().text;
        assert!(notice.contains("Правило перемещено выше"), "{notice}");
        assert!(
            !notice.contains("Правила маршрутизации сохранены"),
            "{notice}"
        );

        assert_eq!(press(&mut app, KeyCode::Char('d')), None);
        let confirm = app.confirm.as_ref().unwrap();
        assert!(confirm.question.contains("Удалить правило"));
        assert!(matches!(&confirm.kind, ConfirmKind::SaveRules { .. }));
        let effect = press(&mut app, KeyCode::Enter);
        assert_eq!(
            effect,
            Some(Effect::SetRoutingRules(RoutingRules {
                rules: vec![rule("direct", &["example.com"], &[])],
            }))
        );
        app.apply(Msg::RoutingDone(Ok(reloaded(false))));
        assert_eq!(app.rules.as_ref().unwrap().rules.len(), 1);
        let notice = &app.notice.as_ref().unwrap().text;
        assert!(notice.contains("Правило удалено"), "{notice}");
        assert!(
            !notice.contains("Правила маршрутизации сохранены"),
            "{notice}"
        );
        assert_eq!(press(&mut app, KeyCode::Esc), None);
        assert_eq!(app.input, InputMode::Normal);
    }

    #[test]
    fn a_failed_rule_save_keeps_the_form_open_for_correction() {
        let mut app = open_rules_app(Vec::new());
        press(&mut app, KeyCode::Char('a'));
        typed(&mut app, "плохой");
        let effect = press(&mut app, KeyCode::Enter);
        assert!(matches!(effect, Some(Effect::SetRoutingRules(_))));
        app.apply(Msg::RoutingDone(Err(
            "домен «плохой» не подходит".to_owned()
        )));
        assert!(app.saving.is_none());
        assert_eq!(app.input, InputMode::RuleForm);
        let form = app.rule_form.as_ref().unwrap();
        assert_eq!(form.error.as_deref(), Some("домен «плохой» не подходит"));
        assert_eq!(app.rules.as_ref().unwrap().rules, Vec::new());
        assert_eq!(press(&mut app, KeyCode::Esc), None);
        assert_eq!(app.input, InputMode::Rules);
        assert!(app.rule_form.is_none());
    }

    #[test]
    fn routing_rules_show_load_errors_and_retry_with_r() {
        let mut app = settings_app(true);
        app.setting_cursor = Setting::Rules.row();
        press(&mut app, KeyCode::Enter);
        app.apply(Msg::RoutingRules(Err("демон не ответил".to_owned())));
        assert_eq!(app.rules_error.as_deref(), Some("демон не ответил"));
        assert!(!app.rules_loading);
        assert_eq!(
            press(&mut app, KeyCode::Char('r')),
            Some(Effect::LoadRouting)
        );
        assert!(app.rules_loading);
        app.apply(Msg::RoutingRules(Ok(RoutingRules::default())));
        assert!(app.rules_error.is_none());
        assert_eq!(app.rules.as_ref().unwrap().rules, Vec::new());
    }

    #[test]
    fn rule_mutations_require_a_successful_load_and_show_stale_load_errors() {
        let mut app = settings_app(true);
        app.setting_cursor = Setting::Rules.row();
        assert_eq!(press(&mut app, KeyCode::Enter), Some(Effect::LoadRouting));
        assert!(app.rules_loading);
        for key in [
            KeyCode::Char('a'),
            KeyCode::Char('e'),
            KeyCode::Char('d'),
            KeyCode::Char('['),
            KeyCode::Char(']'),
        ] {
            assert_eq!(press(&mut app, key), None);
            assert!(app.rule_form.is_none());
            assert!(app.confirm.is_none());
        }
        assert_eq!(app.input, InputMode::Rules);

        app.apply(Msg::RoutingRules(Err("демон не ответил".to_owned())));
        assert_eq!(app.rules_error.as_deref(), Some("демон не ответил"));
        for key in [
            KeyCode::Char('a'),
            KeyCode::Char('e'),
            KeyCode::Char('d'),
            KeyCode::Char('['),
            KeyCode::Char(']'),
        ] {
            assert_eq!(press(&mut app, key), None);
            assert!(app.rule_form.is_none());
            assert!(app.confirm.is_none());
        }

        let cached = RoutingRules {
            rules: vec![rule("direct", &["example.com"], &[])],
        };
        app.rules = Some(cached.clone());
        assert_eq!(press(&mut app, KeyCode::Char('a')), None);
        assert!(
            app.rule_form.is_none(),
            "ошибка обновления блокирует правку"
        );
        assert_eq!(press(&mut app, KeyCode::Char('d')), None);
        assert!(app.confirm.is_none());

        assert_eq!(
            press(&mut app, KeyCode::Char('r')),
            Some(Effect::LoadRouting)
        );
        assert!(app.rules_loading, "старые правила ждут успешного ответа");
        assert_eq!(press(&mut app, KeyCode::Char(']')), None);
        app.apply(Msg::RoutingRules(Err("сеть пропала".to_owned())));
        assert_eq!(app.rules_error.as_deref(), Some("сеть пропала"));
        assert_eq!(app.rules.as_ref(), Some(&cached));
        assert_eq!(press(&mut app, KeyCode::Char('a')), None);
        assert!(app.rule_form.is_none());
    }

    #[test]
    fn submitting_a_rule_without_loaded_rules_is_refused_instead_of_wiping_them() {
        let mut app = open_rules_app(vec![rule("direct", &["example.com"], &[])]);
        press(&mut app, KeyCode::Char('a'));
        typed(&mut app, "example.net");
        app.rules = None;
        assert_eq!(press(&mut app, KeyCode::Enter), None);
        assert!(app.saving.is_none());
        assert_eq!(app.input, InputMode::RuleForm);
        assert!(app.rules.is_none());
        let form = app.rule_form.as_ref().unwrap();
        assert!(
            form.error
                .as_deref()
                .is_some_and(|text| text.contains("не загружены")),
            "{:?}",
            form.error
        );

        app.rules = Some(RoutingRules {
            rules: vec![rule("direct", &["example.com"], &[])],
        });
        app.rules_error = Some("демон не ответил".to_owned());
        assert_eq!(press(&mut app, KeyCode::Enter), None);
        assert!(app.saving.is_none());
        assert_eq!(app.rules.as_ref().unwrap().rules.len(), 1);
        assert!(
            app.rule_form
                .as_ref()
                .unwrap()
                .error
                .as_deref()
                .is_some_and(|text| text.contains("не загрузились")),
        );
    }

    #[test]
    fn saving_blocks_concurrent_rule_actions_and_keeps_pending_rules() {
        let mut app = open_rules_app(vec![
            rule("direct", &["one.example"], &[]),
            rule("proxy", &["two.example"], &[]),
        ]);
        let Some(Effect::SetRoutingRules(sent)) = press(&mut app, KeyCode::Char(']')) else {
            panic!("ожидалось сохранение порядка");
        };
        assert_eq!(app.rules_cursor, 0);
        assert!(app.saving.is_some());
        assert_eq!(app.pending_rules.as_ref(), Some(&sent));

        for key in [
            KeyCode::Char('a'),
            KeyCode::Char('e'),
            KeyCode::Char('d'),
            KeyCode::Char('['),
        ] {
            assert_eq!(press(&mut app, key), None);
            assert!(app.rule_form.is_none());
            assert!(app.confirm.is_none());
        }
        assert_eq!(app.pending_rules.as_ref(), Some(&sent));
        let replacement = RoutingRules {
            rules: vec![rule("block", &["other.example"], &[])],
        };
        assert_eq!(
            app.begin_rules(replacement, "Правила маршрутизации сохранены"),
            None
        );
        assert_eq!(app.pending_rules.as_ref(), Some(&sent));

        app.apply(Msg::RoutingDone(Ok(reloaded(false))));
        assert!(app.saving.is_none());
        assert_eq!(app.pending_rules, None);
        assert_eq!(app.rules_cursor, 1);
        assert_eq!(app.rules.as_ref().unwrap(), &sent);
    }

    #[test]
    fn rule_form_cannot_close_during_save_and_result_stays_truthful() {
        let mut app = open_rules_app(Vec::new());
        press(&mut app, KeyCode::Char('a'));
        typed(&mut app, "example.net");
        assert!(matches!(
            press(&mut app, KeyCode::Enter),
            Some(Effect::SetRoutingRules(_))
        ));
        assert!(app.saving.is_some());
        assert_eq!(press(&mut app, KeyCode::Esc), None);
        assert_eq!(app.input, InputMode::RuleForm);
        assert!(app.rule_form.is_some());
        app.dismiss();
        assert!(app.rule_form.is_some());
        app.apply(Msg::RoutingDone(Ok(reloaded(false))));
        assert!(app.rule_form.is_none());
        assert_eq!(app.input, InputMode::Rules);
        let notice = &app.notice.as_ref().unwrap().text;
        assert!(notice.contains("Правило добавлено"), "{notice}");
        assert!(
            !notice.contains("Правила маршрутизации сохранены"),
            "{notice}"
        );
    }

    #[test]
    fn saving_blocks_second_delete_or_move_of_subscriptions() {
        let mut app = app_with(sample());
        press(&mut app, KeyCode::Char('3'));
        let Some(Effect::Check(edit)) = press(&mut app, KeyCode::Char(']')) else {
            panic!("ожидалась проверка перестановки");
        };
        assert!(app.saving.is_some());
        assert_eq!(app.sub_cursor, 0);
        for key in [KeyCode::Char('d'), KeyCode::Char('n'), KeyCode::Char('e')] {
            assert_eq!(press(&mut app, key), None);
            assert!(app.confirm.is_none());
            assert!(app.sub_form.is_none());
        }
        app.confirm = Some(Confirm {
            question: "Удалить подписку «main»?".to_owned(),
            kind: ConfirmKind::DeleteSubscription("main".to_owned()),
        });
        assert_eq!(press(&mut app, KeyCode::Enter), None);
        assert!(
            app.confirm.is_some(),
            "подтверждение ждёт окончания сохранения"
        );
        app.apply(Msg::Checked {
            edit,
            result: Err("файл только для чтения".to_owned()),
        });
        assert!(app.saving.is_none());
        assert_eq!(app.sub_cursor, 0);
        app.cancel_confirm();
    }

    #[test]
    fn subscription_form_cannot_close_during_save_and_result_stays_truthful() {
        let mut app = app_with(sample());
        press(&mut app, KeyCode::Char('3'));
        press(&mut app, KeyCode::Char('n'));
        press(&mut app, KeyCode::Tab);
        typed(&mut app, "https://new.example.com/secret1234");
        assert!(matches!(
            press(&mut app, KeyCode::Enter),
            Some(Effect::Subscription(_))
        ));
        assert!(app.saving.is_some());
        assert_eq!(press(&mut app, KeyCode::Esc), None);
        assert_eq!(app.input, InputMode::SubForm);
        assert!(app.sub_form.is_some());
        assert!(
            app.notice
                .as_ref()
                .unwrap()
                .text
                .contains("Идёт сохранение")
        );
        app.dismiss();
        assert!(app.sub_form.is_some());
        app.apply(Msg::Subscription(Ok(added_reload())));
        assert!(app.sub_form.is_none());
        assert_eq!(app.input, InputMode::Normal);
        let notice = &app.notice.as_ref().unwrap().text;
        assert!(notice.contains("Подписка добавлена"), "{notice}");
        assert!(!notice.contains("Подписка удалена"), "{notice}");
    }

    #[test]
    fn rule_move_cursor_stays_when_saving_fails() {
        let mut app = open_rules_app(vec![
            rule("direct", &["one.example"], &[]),
            rule("proxy", &["two.example"], &[]),
        ]);
        assert!(matches!(
            press(&mut app, KeyCode::Char(']')),
            Some(Effect::SetRoutingRules(_))
        ));
        assert_eq!(app.rules_cursor, 0);
        app.apply(Msg::RoutingDone(Err("нельзя".to_owned())));
        assert_eq!(app.rules_cursor, 0);
        assert_eq!(app.rules.as_ref().unwrap().rules[0].action, "direct");
    }

    #[test]
    fn entering_the_settings_tab_asks_the_daemon_for_fresh_values() {
        let mut app = App::new(NOW);
        assert_eq!(
            press(&mut app, KeyCode::Char('5')),
            Some(Effect::LoadSettings)
        );
        assert_eq!(press(&mut app, KeyCode::Char('5')), None);
        assert_eq!(press(&mut app, KeyCode::Char('3')), None);
        assert_eq!(
            press(&mut app, KeyCode::Char('5')),
            Some(Effect::LoadSettings)
        );
    }

    #[test]
    fn subscription_names_come_from_the_status_first() {
        let mut app = app_with(sample());
        assert_eq!(app.subscription_names(), ["main", "backup"]);
        app.status = None;
        assert_eq!(app.subscription_names(), ["main", "backup"]);
    }

    #[test]
    fn tab_and_enter_move_focus_between_the_node_table_and_details() {
        let mut app = nodes_app(sample());
        app.screen_width = 160;
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.focus, Focus::Details);
        assert!(!app.details, "на широком экране подробности не окно");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.focus, Focus::Table);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.focus, Focus::Details);
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.focus, Focus::Table);
        assert!(!app.quit);
        press(&mut app, KeyCode::Esc);
        assert!(app.quit);
    }

    #[test]
    fn arrows_scroll_only_the_focused_panel() {
        let mut app = nodes_app(sample());
        app.screen_width = 160;
        let cursor = app.cursor;
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::PageDown);
        assert_eq!(app.cursor, cursor);
        assert!(app.details_offset > 0);
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Down);
        assert_ne!(app.cursor, cursor);
        assert_eq!(app.details_offset, 0);
    }

    #[test]
    fn escape_clears_each_node_filter_before_it_quits() {
        let mut app = nodes_app(sample());
        press(&mut app, KeyCode::Char('d'));
        assert!(app.filters.hide_dead);
        press(&mut app, KeyCode::Esc);
        assert!(!app.filters.hide_dead);
        assert!(!app.quit);

        press(&mut app, KeyCode::Char('e'));
        assert!(app.filters.hide_excluded);
        press(&mut app, KeyCode::Esc);
        assert!(!app.filters.hide_excluded);
        assert!(!app.quit);

        press(&mut app, KeyCode::Char('h'));
        typed(&mut app, "FI*");
        assert!(matches!(
            press(&mut app, KeyCode::Enter),
            Some(Effect::SavePrefs(_))
        ));
        assert_eq!(app.filters.hidden, ["FI*"]);
        assert!(matches!(
            press(&mut app, KeyCode::Esc),
            Some(Effect::SavePrefs(_))
        ));
        assert_eq!(app.filters.hidden, Vec::<String>::new());
        assert!(!app.quit);
    }

    #[test]
    fn escape_clears_filters_before_it_closes_details() {
        let mut app = nodes_app(sample());
        app.screen_width = 100;
        press(&mut app, KeyCode::Enter);
        assert!(app.details);
        press(&mut app, KeyCode::Char('d'));
        press(&mut app, KeyCode::Esc);
        assert!(!app.filters.hide_dead);
        assert!(app.details, "фильтр сброшен, окно ещё открыто");
        press(&mut app, KeyCode::Esc);
        assert!(!app.details);
        press(&mut app, KeyCode::Esc);
        assert!(app.quit);
    }

    #[test]
    fn escape_clears_the_journal_warnings_filter() {
        let mut app = app_with(sample());
        press(&mut app, KeyCode::Char('4'));
        press(&mut app, KeyCode::Char('w'));
        assert!(app.filters.warnings);
        press(&mut app, KeyCode::Esc);
        assert!(!app.filters.warnings);
        assert!(!app.quit);
    }

    #[test]
    fn the_help_scrolls_without_closing_on_arrow_keys() {
        let mut app = app_with(sample());
        press(&mut app, KeyCode::Char('?'));
        assert_eq!(app.input, InputMode::Help);
        press(&mut app, KeyCode::PageDown);
        assert!(app.help_offset > 0);
        assert_eq!(app.input, InputMode::Help);
        press(&mut app, KeyCode::Home);
        assert_eq!(app.help_offset, 0);
        press(&mut app, KeyCode::Char('q'));
        assert_eq!(app.input, InputMode::Normal);
        assert!(!app.quit);
    }

    #[test]
    fn tab_keeps_the_draft_of_each_mask_list_and_saves_all_changed_ones() {
        let mut app = app_with(sample());
        press(&mut app, KeyCode::Char('3'));
        press(&mut app, KeyCode::Char('m'));
        app.apply(Msg::Settings(Ok(empty_view())));
        typed(&mut app, "NL*");
        assert!(app.sub_edit.as_ref().unwrap().dirty(ListKind::Allow));
        press(&mut app, KeyCode::Tab);
        let edit = app.sub_edit.as_ref().unwrap();
        assert_eq!(edit.kind, ListKind::Deny);
        assert_eq!(edit.text.text(), "");
        typed(&mut app, "DE*");
        press(&mut app, KeyCode::BackTab);
        let edit = app.sub_edit.as_ref().unwrap();
        assert_eq!(edit.kind, ListKind::Allow);
        assert_eq!(edit.text.text(), "NL*");
        assert!(edit.dirty(ListKind::Allow));
        assert!(edit.dirty(ListKind::Deny));
        let Some(Effect::Check(change)) = press(&mut app, KeyCode::Enter) else {
            panic!("ожидалась проверка масок");
        };
        let keys: Vec<&str> = change
            .changes
            .iter()
            .map(|change| change.key.as_str())
            .collect();
        assert_eq!(keys, ["allow", "deny"]);
    }

    #[test]
    fn escape_is_not_needed_to_leave_a_single_changed_mask_list() {
        let mut app = app_with(sample());
        press(&mut app, KeyCode::Char('3'));
        press(&mut app, KeyCode::Char('m'));
        app.apply(Msg::Settings(Ok(empty_view())));
        assert_eq!(press(&mut app, KeyCode::Enter), None);
        assert_eq!(app.input, InputMode::Normal);
        assert!(app.notice.as_ref().unwrap().text.contains("не изменены"));
    }

    #[test]
    fn the_subscription_list_scrolls_to_the_selection_and_counts_it() {
        let mut app = app_with(sample());
        let names: Vec<String> = (0..12).map(|index| format!("sub{index}")).collect();
        if let Some(status) = app.status.as_mut() {
            let template = status.subscriptions[0].clone();
            status.subscriptions = names
                .iter()
                .map(|name| SubscriptionStatus {
                    name: name.clone(),
                    ..template.clone()
                })
                .collect();
        }
        press(&mut app, KeyCode::Char('3'));
        app.keep_sub_visible(5);
        press(&mut app, KeyCode::End);
        assert_eq!(app.sub_cursor, 11);
        assert_eq!(app.sub_offset, 7);
        press(&mut app, KeyCode::Home);
        assert_eq!(app.sub_cursor, 0);
        assert_eq!(app.sub_offset, 0);
    }

    #[test]
    fn the_search_matches_the_visible_name_the_id_and_the_subscription() {
        let mut nodes = vec![
            node("main", "x1", NodeStatus::Alive),
            node("main", "x2", NodeStatus::Alive),
        ];
        nodes[0].name = "🇩🇪 Берлин".to_owned();
        nodes[1].name = "Прага".to_owned();
        let mut app = nodes_app(nodes);
        press(&mut app, KeyCode::Char('/'));
        typed(&mut app, "Берлин");
        assert_eq!(visible_ids(&app), ["main/x1"]);
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('/'));
        typed(&mut app, "Прага");
        assert_eq!(visible_ids(&app), ["main/x2"]);
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('/'));
        typed(&mut app, "main");
        assert_eq!(visible_ids(&app).len(), 2);
    }

    #[test]
    fn a_failed_settings_load_is_visible_and_retried_with_r() {
        let mut app = App::new(NOW);
        press(&mut app, KeyCode::Char('5'));
        app.apply(Msg::Settings(Err("демон не ответил\nдетали".to_owned())));
        assert_eq!(
            app.settings_state,
            SettingsState::Failed("демон не ответил".to_owned())
        );
        assert_eq!(press(&mut app, KeyCode::Enter), None);
        assert!(app.notice.as_ref().unwrap().text.contains("не загрузились"));
        assert_eq!(
            press(&mut app, KeyCode::Char('r')),
            Some(Effect::LoadSettings)
        );
        assert_eq!(app.settings_state, SettingsState::Loading);
        app.apply(Msg::Settings(Ok(settings_view(true))));
        assert_eq!(app.settings_state, SettingsState::Ready);
    }

    #[test]
    fn a_long_line_edit_scrolls_to_its_cursor_and_home_end_move_it() {
        let mut edit = LineEdit::new("x".repeat(60));
        let shown = edit.display(20);
        assert!(shown.starts_with('…'), "{shown}");
        assert!(shown.ends_with('█'), "{shown}");
        assert_eq!(crate::term::display_width(&shown), 20);
        edit.home();
        assert!(edit.display(20).starts_with('█'));
        edit.end();
        edit.left();
        edit.push('!');
        let text = edit.text();
        assert!(text.ends_with("x!x"), "{text}");
        for width in [44, 80] {
            let shown = LineEdit::new("д".repeat(200)).display(width);
            assert!(crate::term::display_width(&shown) <= width, "{width}");
            assert!(shown.ends_with('█'), "{width}");
        }
    }

    #[test]
    fn settings_actions_wait_for_fresh_data_and_preserve_mask_lists() {
        let mut app = nodes_app(sample());
        app.sub_lists = vec![
            ("main".to_owned(), ListKind::Allow, vec!["A*".to_owned()]),
            ("main".to_owned(), ListKind::Deny, vec!["B*".to_owned()]),
        ];
        app.deny = vec![("main".to_owned(), vec!["B*".to_owned()])];
        assert_eq!(
            app.apply(Msg::Connected),
            Some(Effect::LoadSettings),
            "подключение перечитывает настройки"
        );
        let error = Msg::Settings(Err("демон не ответил".to_owned()));
        app.apply(error);
        assert_eq!(app.deny, [("main".to_owned(), vec!["B*".to_owned()])]);
        assert_eq!(app.sub_lists[0].2, ["A*"]);
        assert_eq!(app.sub_lists[1].2, ["B*"]);

        assert_eq!(
            press(&mut app, KeyCode::Char('x')),
            Some(Effect::LoadSettings)
        );
        assert!(app.exclude.is_none());
        app.apply(Msg::Settings(Err("снова ошибка".to_owned())));
        assert!(app.exclude.is_none());
        assert_eq!(app.deny, [("main".to_owned(), vec!["B*".to_owned()])]);
        assert_eq!(app.sub_lists.len(), 2);
        assert!(
            app.notice
                .as_ref()
                .is_some_and(|notice| notice.text.contains("не загружены"))
        );

        // Внешнее изменение: диалог открывается по свежему deny и сохраняет его.
        assert_eq!(
            press(&mut app, KeyCode::Char('x')),
            Some(Effect::LoadSettings)
        );
        app.apply(Msg::Settings(Ok(SettingsView {
            items: vec![mask_item("main", "deny", &["B*", "EXT*"])],
        })));
        let dialog = app.exclude.as_ref().expect("диалог после свежих настроек");
        assert_eq!(dialog.choices, ["NL-1", "NL-1*"]);
        let Some(Effect::Check(edit)) = press(&mut app, KeyCode::Enter) else {
            panic!("ожидалась проверка исключения");
        };
        assert_eq!(
            edit.changes[0].value,
            SettingValue::Texts(vec!["B*".to_owned(), "EXT*".to_owned(), "NL-1".to_owned()])
        );
    }

    #[test]
    fn subscription_mask_editor_waits_for_fresh_data_and_keeps_external_lists() {
        let mut app = app_with(sample());
        app.sub_lists = vec![("main".to_owned(), ListKind::Deny, vec!["OLD*".to_owned()])];
        press(&mut app, KeyCode::Char('3'));
        assert_eq!(
            press(&mut app, KeyCode::Char('m')),
            Some(Effect::LoadSettings)
        );
        assert!(app.sub_edit.is_none());
        app.apply(Msg::Settings(Err("сбой".to_owned())));
        assert!(app.sub_edit.is_none());
        assert_eq!(
            app.sub_lists,
            [("main".to_owned(), ListKind::Deny, vec!["OLD*".to_owned()])]
        );

        assert_eq!(
            press(&mut app, KeyCode::Char('m')),
            Some(Effect::LoadSettings)
        );
        app.apply(Msg::Settings(Ok(masks_view(
            "main",
            &["OLD*", "EXT*"],
            &["KEEP*"],
            &["TOP*"],
        ))));
        let edit = app.sub_edit.as_ref().expect("диалог масок");
        assert_eq!(edit.text.text(), "OLD*, EXT*");
        assert_eq!(app.input, InputMode::SubMasks);

        // Если настройки перечитались с ошибкой, Enter не отправляет маски,
        // а сначала просит свежие данные.
        app.apply(Msg::Settings(Err("сбой".to_owned())));
        assert_eq!(press(&mut app, KeyCode::Enter), Some(Effect::LoadSettings));
        assert!(app.sub_edit.is_some(), "диалог остаётся открытым");
        assert!(app.saving.is_none());
        app.apply(Msg::Settings(Ok(masks_view(
            "main",
            &["OLD*", "EXT*"],
            &["KEEP*"],
            &["TOP*"],
        ))));

        // Ответ без части списков не затирает уже известные allow/deny/priority.
        app.apply(Msg::Settings(Ok(SettingsView {
            items: vec![mask_item("main", "allow", &["NEW*"])],
        })));
        assert_eq!(app.sub_masks("main", ListKind::Allow), ["NEW*"]);
        assert_eq!(app.sub_masks("main", ListKind::Deny), ["KEEP*"]);
        assert_eq!(app.sub_masks("main", ListKind::Priority), ["TOP*"]);
        app.apply(Msg::Settings(Ok(empty_view())));
        assert_eq!(app.sub_masks("main", ListKind::Allow), ["NEW*"]);
        assert_eq!(app.sub_masks("main", ListKind::Deny), ["KEEP*"]);
        assert_eq!(app.sub_masks("main", ListKind::Priority), ["TOP*"]);
    }

    #[test]
    fn wheel_follows_modes_help_and_field_owner() {
        let mut app = nodes_app(many(30));
        let at = Instant::now();
        let wheel = |kind, app: &mut App| {
            app.handle_mouse(
                MouseEvent {
                    kind,
                    column: 5,
                    row: 5,
                    modifiers: KeyModifiers::NONE,
                },
                at,
            );
        };
        app.confirm = Some(Confirm {
            question: "вопрос".to_owned(),
            kind: ConfirmKind::Edit(Edit {
                changes: Vec::new(),
                done: String::new(),
                row: None,
                warn: None,
            }),
        });
        wheel(MouseEventKind::ScrollDown, &mut app);
        assert_eq!(app.cursor, 0, "в подтверждении колесо игнорируется");
        app.confirm = None;
        app.exclude = Some(ExcludeDialog {
            subscription: "main".to_owned(),
            node: "main/NL-1".to_owned(),
            choices: vec!["NL-1".to_owned()],
            selected: 0,
            remove: false,
        });
        wheel(MouseEventKind::ScrollDown, &mut app);
        assert_eq!(app.cursor, 0, "в диалоге исключения колесо игнорируется");
        app.exclude = None;

        press(&mut app, KeyCode::Char('?'));
        wheel(MouseEventKind::ScrollDown, &mut app);
        assert_eq!(app.help_offset, WHEEL_ROWS);
        wheel(MouseEventKind::ScrollUp, &mut app);
        assert_eq!(app.help_offset, 0);
        app.input = InputMode::Normal;
        wheel(MouseEventKind::ScrollDown, &mut app);
        assert_eq!(app.cursor, WHEEL_ROWS);

        // В поле колесо не двигает выбранную строку, а Enter правит ту строку,
        // для которой поле открыто.
        let mut settings = settings_app(true);
        settings.setting_cursor = Setting::Failures.row();
        press(&mut settings, KeyCode::Enter);
        assert_eq!(settings.input, InputMode::Field);
        wheel(MouseEventKind::ScrollDown, &mut settings);
        assert_eq!(settings.setting_cursor, Setting::Failures.row());
        settings.setting_cursor = Setting::CheckInterval.row();
        settings.field = LineEdit::new("x");
        assert_eq!(press(&mut settings, KeyCode::Enter), None);
        assert_eq!(
            settings.setting_error.as_ref().map(|(row, _)| *row),
            Some(Setting::Failures.row())
        );
        settings.field = LineEdit::new("5");
        let edit = checked_edit(press(&mut settings, KeyCode::Enter));
        assert_eq!(edit.row, Some(Setting::Failures.row()));
        assert_eq!(edit.changes[0].key, "failures");

        let mut masks = nodes_app(sample());
        press(&mut masks, KeyCode::Char('h'));
        assert_eq!(masks.input, InputMode::Masks);
        wheel(MouseEventKind::ScrollDown, &mut masks);
        assert_eq!(masks.cursor, 0, "в масках колесо не двигает узлы");
    }

    #[test]
    fn names_toggle_refilters_and_name_sort_uses_visible_names() {
        let mut nodes = vec![
            node("main", "🇩🇪 Я", NodeStatus::Alive),
            node("main", "X", NodeStatus::Alive),
        ];
        nodes[0].name = "🇩🇪 Я".to_owned();
        let mut app = nodes_app(nodes);
        press(&mut app, KeyCode::Char('o'));
        press(&mut app, KeyCode::Char('o'));
        assert_eq!(app.filters.sort, SortBy::Name);
        assert_eq!(visible_ids(&app), ["main/🇩🇪 Я", "main/X"]);
        press(&mut app, KeyCode::Char('5'));
        app.setting_cursor = Setting::Names.row();
        assert!(matches!(
            press(&mut app, KeyCode::Enter),
            Some(Effect::SavePrefs(_))
        ));
        assert_eq!(app.names, NameStyle::AsIs);
        assert_eq!(visible_ids(&app), ["main/X", "main/🇩🇪 Я"]);
    }

    #[test]
    fn line_edit_display_keeps_cursor_on_wide_and_odd_widths() {
        let samples = ["abcdef", "ддд", "aдb", "🇩🇪x", "д"];
        for text in samples {
            let mut edit = LineEdit::new(text);
            let count = edit.chars();
            for cursor in 0..=count {
                edit.cursor = cursor;
                for width in 1..=9 {
                    let shown = edit.display(width);
                    assert!(shown.contains('█'), "{text:?} {cursor} {width}: {shown:?}");
                    assert!(
                        crate::term::display_width(&shown) <= width,
                        "{text:?} {cursor} {width}: {shown:?}"
                    );
                }
            }
        }
    }
}
