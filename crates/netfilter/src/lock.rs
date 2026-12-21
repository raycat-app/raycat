//! Один владелец правил перехвата на хост.
//!
//! Демон держит блокировку всё время работы, а `raycat netfilter cleanup` — на время
//! снятия правил. Второй экземпляр получает понятную ошибку вместо того, чтобы
//! молча перезаписывать чужие правила.

use std::io;
use std::net::{Ipv4Addr, TcpListener};

use anyhow::{Context, Result, bail};

/// Привилегированный TCP-порт, которым владеет процесс с правами на правила перехвата.
///
/// Блокировка — это занятый сокет в текущем сетевом пространстве имён. Ядро атомарно
/// выдаёт порт только одному владельцу и освобождает его при завершении процесса
/// (включая `SIGKILL`), поэтому «зависшей» блокировки после аварии не бывает. Порт
/// меньше 1024 нельзя занять непривилегированному пользователю в том же netns, если
/// `net.ipv4.ip_unprivileged_port_start` не опущен ниже него (по умолчанию 1024).
/// Для привязки нужен `CAP_NET_BIND_SERVICE`; он уже есть у службы systemd и у
/// обычного root-контейнера Docker.
pub const NETFILTER_LOCK_PORT: u16 = 1023;

const _: () = assert!(NETFILTER_LOCK_PORT < 1024);

/// Блокировка владения правилами перехвата в одном сетевом пространстве имён.
#[derive(Debug)]
pub struct NetfilterLock {
    /// Держит порт занятым, пока жив объект; при закрытии ядро освобождает порт.
    _listener: TcpListener,
}

impl NetfilterLock {
    /// Занимает блокировку netns, не дожидаясь: чужая блокировка — ошибка.
    pub fn acquire() -> Result<Self> {
        Self::acquire_port(NETFILTER_LOCK_PORT)
    }

    fn acquire_port(port: u16) -> Result<Self> {
        match TcpListener::bind((Ipv4Addr::LOCALHOST, port)) {
            Ok(listener) => Ok(Self {
                _listener: listener,
            }),
            Err(error) if error.kind() == io::ErrorKind::AddrInUse => bail!(
                "правилами перехвата уже управляет другой экземпляр raycat в этом netns: \
                 порт блокировки {port} занят (возможно, другим процессом). \
                 Остановите лишний экземпляр (systemctl stop raycat / docker stop) и повторите"
            ),
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => bail!(
                "не удалось занять порт блокировки {port} в этом netns: нужен \
                 CAP_NET_BIND_SERVICE (порт ниже 1024) или пониженный \
                 net.ipv4.ip_unprivileged_port_start: {error}"
            ),
            Err(error) => Err(error).with_context(|| {
                format!("не удалось заблокировать netns портом {port} для правил")
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn free_port() -> u16 {
        let listener =
            TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("свободный порт для теста");
        listener.local_addr().expect("адрес").port()
    }

    #[test]
    fn the_lock_port_is_the_reserved_privileged_port() {
        assert_eq!(NETFILTER_LOCK_PORT, 1023);
    }

    #[test]
    fn the_second_instance_gets_a_clear_error() {
        let port = free_port();
        let first = NetfilterLock::acquire_port(port).expect("первая блокировка");
        let error = NetfilterLock::acquire_port(port)
            .expect_err("вторая блокировка не должна получиться")
            .to_string();
        assert!(error.contains("другой экземпляр"), "{error}");
        assert!(error.contains("netns"), "{error}");
        drop(first);
        NetfilterLock::acquire_port(port).expect("после освобождения блокировка берётся");
    }

    #[test]
    fn a_foreign_listener_on_the_lock_port_is_reported() {
        let port = free_port();
        let foreign = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).expect("чужой слушатель");
        let error = NetfilterLock::acquire_port(port)
            .expect_err("занятый порт не должен становиться блокировкой")
            .to_string();
        assert!(error.contains("порт блокировки"), "{error}");
        assert!(error.contains("netns"), "{error}");
        drop(foreign);
        NetfilterLock::acquire_port(port).expect("после освобождения порт свободен");
    }
}
