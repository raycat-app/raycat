//! Один владелец правил перехвата на хост.
//!
//! Демон держит блокировку всё время работы, а `raycat netfilter cleanup` — на время
//! снятия правил. Второй экземпляр получает понятную ошибку вместо того, чтобы
//! молча перезаписывать чужие правила.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;

use anyhow::{Context, Result, bail};

/// Блокировка `flock` на inode сетевого пространства имён.
///
/// `/proc/self/ns/net` — один и тот же nsfs-inode у всех процессов и контейнеров в
/// общем netns, поэтому flock видит второй экземпляр даже при разных state dir и
/// разных каталогах `/run`. Для разных netns блокировки независимы.
#[derive(Debug)]
pub struct NetfilterLock {
    _file: File,
}

impl NetfilterLock {
    /// Занимает блокировку netns, не дожидаясь: чужая блокировка — ошибка.
    pub fn acquire() -> Result<Self> {
        let file = File::open("/proc/self/ns/net")
            .context("не удалось открыть /proc/self/ns/net для блокировки правил")?;
        match flock(&file) {
            Ok(()) => Ok(Self { _file: file }),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => bail!(
                "правилами перехвата уже управляет другой экземпляр raycat в этом netns. \
                 Остановите его (systemctl stop raycat / docker stop) и повторите"
            ),
            Err(error) => Err(error).context("не удалось заблокировать netns для правил"),
        }
    }
}

#[allow(unsafe_code)]
fn flock(file: &File) -> io::Result<()> {
    loop {
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if result == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_second_instance_gets_a_clear_error() {
        let first = NetfilterLock::acquire().expect("первая блокировка");
        let error = NetfilterLock::acquire()
            .expect_err("вторая блокировка не должна получиться")
            .to_string();
        assert!(error.contains("другой экземпляр"), "{error}");
        assert!(error.contains("netns"), "{error}");
        drop(first);
        NetfilterLock::acquire().expect("после освобождения блокировка берётся");
    }
}
