//! Один владелец правил перехвата на хост.
//!
//! Демон держит блокировку всё время работы, а `raycat netfilter cleanup` — на время
//! снятия правил. Второй экземпляр получает понятную ошибку вместо того, чтобы
//! молча перезаписывать чужие правила.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;

use anyhow::{Context, Result, bail};

/// Блокировка `flock` на время жизни значения: снимается при `Drop`, в том числе
/// после аварии процесса.
#[derive(Debug)]
pub struct NetfilterLock {
    _file: File,
}

impl NetfilterLock {
    /// Занимает блокировку, не дожидаясь: чужая блокировка — ошибка с объяснением.
    /// Каталог блокировки создаётся с правами 0700, файл — 0600.
    pub fn acquire(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)
                .with_context(|| format!("не удалось создать каталог {}", parent.display()))?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("не удалось открыть файл блокировки {}", path.display()))?;
        match flock(&file) {
            Ok(()) => Ok(Self { _file: file }),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => bail!(
                "правилами перехвата уже управляет другой экземпляр raycat: файл {} занят. \
                 Остановите его (systemctl stop raycat) и повторите",
                path.display()
            ),
            Err(error) => {
                Err(error).with_context(|| format!("не удалось заблокировать {}", path.display()))
            }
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
        let dir = tempfile::tempdir().expect("временный каталог");
        let path = dir.path().join("netfilter.lock");
        let first = NetfilterLock::acquire(&path).expect("первая блокировка");
        let error = NetfilterLock::acquire(&path)
            .expect_err("вторая блокировка не должна получиться")
            .to_string();
        assert!(error.contains("другой экземпляр"), "{error}");
        assert!(error.contains("netfilter.lock"), "{error}");
        drop(first);
        NetfilterLock::acquire(&path).expect("после освобождения блокировка берётся");
    }

    #[test]
    fn the_directory_and_file_are_private() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().expect("временный каталог");
        let path = dir.path().join("run/netfilter.lock");
        let _lock = NetfilterLock::acquire(&path).expect("блокировка");
        let file = fs::metadata(&path).expect("файл блокировки");
        assert_eq!(file.permissions().mode() & 0o777, 0o600);
        let parent = fs::metadata(path.parent().expect("каталог")).expect("каталог блокировки");
        assert_eq!(parent.permissions().mode() & 0o777, 0o700);
    }
}
