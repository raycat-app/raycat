//! Настройки raycat: модель, загрузка из TOML, переопределения из окружения, проверка.

pub mod edit;
pub use edit::write_private;
mod envvars;
mod error;
mod link;
mod load;
mod model;
pub mod names;
mod pattern;
mod raw;
mod secure;
mod show;
mod suggest;
mod units;
mod validate;

pub use error::{Error, Problem};
pub use load::{Env, read_file_text};
pub use model::{
    Action, App, Config, DEFAULT_UPDATE_INTERVAL, Device, Dns, DomainMatch, Exit, ExitTarget, Lan,
    LogLevel, Logging, Mode, Pin, Platform, ProxyAuth, Routing, Rule, Secret, Selection,
    Subscription, TcpCongestion, Xray,
};
pub use pattern::{Pattern, escape_literal};
pub use secure::read_private;
pub use show::effective;
pub use units::format_duration;
pub use validate::domain_name_problem;

#[cfg(feature = "schema")]
#[doc(hidden)]
pub fn settings_schema() -> schemars::Schema {
    schemars::schema_for!(raw::Raw)
}
