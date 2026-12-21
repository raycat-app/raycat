use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::reason::{Reason, Warning};

/// Узел, из которого выбирает движок.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    /// Стабильный ключ узла, например «подписка/имя узла»; по нему хранится история.
    /// Формирует вызывающий, между пересборками конфига он не меняется.
    pub id: String,
    /// Текущий тег выхода узла в конфиге xray; при пересборке может сдвинуться.
    pub tag: String,
    /// Позиция подписки в порядке приоритета: меньше — важнее.
    pub subscription_index: usize,
    pub subscription: String,
    pub name: String,
    /// Приоритет узла внутри подписки: индекс первой совпавшей маски `priority`,
    /// меньше — важнее. Узлам без совпадения ставят [`Candidate::UNRANKED`].
    pub rank: u32,
}

impl Candidate {
    pub const UNRANKED: u32 = u32::MAX;
}

/// Узел, закреплённый вручную.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinTarget {
    pub subscription: String,
    pub node: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    /// Сколько проверок подряд без ответа делают узел мёртвым.
    pub failures: u32,
    /// Насколько быстрее текущего должен быть узел того же приоритета, чтобы на него перейти.
    pub switch_gain: Duration,
    /// Сколько приоритетный узел должен непрерывно жить, чтобы вернуться на него.
    pub return_delay: Duration,
    /// Учитывать свежие замеры скорости при выборе и переключении.
    #[serde(default = "prefer_speed_default")]
    pub prefer_speed: bool,
    /// Сколько времени замер скорости считается свежим.
    #[serde(default = "speed_ttl_default")]
    pub speed_ttl: Duration,
    pub pin: Option<PinTarget>,
}

fn prefer_speed_default() -> bool {
    true
}

fn speed_ttl_default() -> Duration {
    Duration::from_secs(6 * 3_600)
}

/// Последний замер скорости узла: биты в секунду и время замера.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpeedSample {
    pub id: String,
    pub bits_per_sec: u64,
    pub measured_at: Duration,
}

/// Результат одной проверки узла из observatory xray.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Health {
    pub tag: String,
    pub alive: bool,
    pub latency_ms: u64,
    /// Время последней проверки. Запись с тем же временем, что уже учтено,
    /// новой проверкой не считается; запись с меньшим временем принимается как
    /// шаг часов назад. Узлы, которых ещё не проверяли, в список не попадают.
    pub checked_at: Duration,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Alive,
    Dead,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    /// Тег выбранного узла; `None`, только если кандидатов нет.
    pub selected: Option<String>,
    pub selected_id: Option<String>,
    pub previous: Option<String>,
    pub previous_id: Option<String>,
    pub changed: bool,
    pub reason: Reason,
    pub warnings: Vec<Warning>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeInfo {
    pub id: String,
    pub tag: String,
    pub subscription: String,
    pub name: String,
    pub status: Status,
    /// Задержка последней удачной проверки; только у живых узлов.
    pub latency_ms: Option<u64>,
    /// Неудачных проверок подряд.
    pub failures: u32,
    /// Сколько узел непрерывно жив, в секундах.
    pub alive_for_secs: Option<u64>,
    pub last_error: Option<String>,
    pub selected: bool,
    pub pinned: bool,
    /// Последний замер скорости, даже устаревший; `None` — замеров не было.
    #[serde(default)]
    pub speed_bps: Option<u64>,
    /// Unix-время последнего замера скорости.
    #[serde(default)]
    pub speed_at: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub selected: Option<String>,
    pub selected_id: Option<String>,
    pub nodes: Vec<NodeInfo>,
}
