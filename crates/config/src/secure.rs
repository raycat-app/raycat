//! Безопасное открытие файлов настроек и секретов от root: без перехода по
//! символическим ссылкам, с проверкой прав каталогов и владельца/physical mode.

use std::ffi::{CString, OsStr};
use std::fs::{File, Metadata};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

pub(crate) enum OpenError {
    Io(io::Error),
    Insecure(String),
}

/// Открывает файл для чтения. Для root путь проходится по компонентам с `openat` и
/// `O_NOFOLLOW`: символическая ссылка в любом месте пути отклоняется, а каталоги не
/// должны быть доступны на запись группе или всем (кроме sticky-каталогов вроде `/tmp`,
/// где чужой элемент нельзя удалить или переименовать).
pub(crate) fn open_checked(path: &Path, root: bool) -> Result<(File, Metadata), OpenError> {
    if !root {
        let file = File::open(path).map_err(OpenError::Io)?;
        let meta = file.metadata().map_err(OpenError::Io)?;
        return Ok((file, meta));
    }
    open_root(path)
}

fn open_root(path: &Path) -> Result<(File, Metadata), OpenError> {
    let base = if path.is_absolute() {
        Path::new("/")
    } else {
        Path::new(".")
    };
    let mut dir = open_dir(base)?;
    check_dir_mode(base, &dir.metadata().map_err(OpenError::Io)?)?;
    let mut display = if path.is_absolute() {
        PathBuf::from("/")
    } else {
        PathBuf::new()
    };
    let components: Vec<Component<'_>> = path
        .components()
        .filter(|component| !matches!(component, Component::RootDir | Component::CurDir))
        .collect();
    if components.is_empty() {
        return Err(OpenError::Insecure(format!(
            "{} не является обычным файлом",
            path.display()
        )));
    }
    for (index, component) in components.iter().enumerate() {
        let last = index + 1 == components.len();
        match component {
            Component::Normal(name) => {
                display.push(name);
                if is_symlink(&dir, name).map_err(OpenError::Io)? {
                    return Err(OpenError::Insecure(symlink_message(&display)));
                }
                if last {
                    let file = open_file_at(&dir, name, &display)?;
                    let meta = file.metadata().map_err(OpenError::Io)?;
                    if !meta.is_file() {
                        return Err(OpenError::Io(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!("{} не является обычным файлом", display.display()),
                        )));
                    }
                    if let Some(message) = private_file_problem(&display, meta.permissions().mode())
                    {
                        return Err(OpenError::Insecure(message));
                    }
                    return Ok((file, meta));
                }
                let next = open_dir_at(&dir, name, &display)?;
                check_dir_mode(&display, &next.metadata().map_err(OpenError::Io)?)?;
                dir = next;
            }
            Component::ParentDir => {
                display.push("..");
                if last {
                    return Err(OpenError::Io(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("{} не является обычным файлом", display.display()),
                    )));
                }
                let next = open_dir_at(&dir, OsStr::new(".."), &display)?;
                check_dir_mode(&display, &next.metadata().map_err(OpenError::Io)?)?;
                dir = next;
            }
            Component::RootDir | Component::CurDir => {}
            Component::Prefix(_) => {
                return Err(OpenError::Io(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "путь с префиксом не поддерживается",
                )));
            }
        }
    }
    Err(OpenError::Io(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{} не является файлом", path.display()),
    )))
}

fn symlink_message(path: &Path) -> String {
    format!(
        "путь {} содержит символическую ссылку; root-демон по ссылкам не ходит",
        path.display()
    )
}

fn check_dir_mode(path: &Path, metadata: &Metadata) -> Result<(), OpenError> {
    let mode = metadata.permissions().mode();
    // Sticky-каталог не даёт постороннему удалить или переименовать чужой элемент,
    // поэтому /tmp не мешает чтению root-конфига в тестах и контейнерах.
    if mode & 0o022 != 0 && mode & 0o1000 == 0 {
        return Err(OpenError::Insecure(format!(
            "каталог {} доступен на запись группе или всем (права {:03o}); root-демон не читает файлы из такого каталога",
            path.display(),
            mode & 0o7777
        )));
    }
    Ok(())
}

#[allow(unsafe_code)]
fn open_dir(path: &Path) -> Result<File, OpenError> {
    let bytes = path.as_os_str().as_bytes();
    let name = CString::new(bytes).map_err(|_| {
        OpenError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "путь содержит NUL",
        ))
    })?;
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `name` — корректная NUL-терминированная строка; open не трогает память.
    let fd = unsafe { libc::open(name.as_ptr(), flags) };
    if fd < 0 {
        return Err(OpenError::Io(io::Error::last_os_error()));
    }
    // SAFETY: fd только что успешно открыт и принадлежит нам.
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[allow(unsafe_code)]
fn is_symlink(dir: &File, name: &OsStr) -> io::Result<bool> {
    let name = CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "имя содержит NUL"))?;
    // SAFETY: stat — выходная структура, fstatat заполняет её; указатель на имя валиден.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: аргументы валидны, AT_SYMLINK_NOFOLLOW не разыменовывает ссылку.
    let result = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            &raw mut stat,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((stat.st_mode & libc::S_IFMT) == libc::S_IFLNK)
}

#[allow(unsafe_code)]
fn openat(dir: &File, name: &OsStr, flags: i32) -> io::Result<File> {
    let name = CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "имя содержит NUL"))?;
    // SAFETY: dir — живой дескриптор каталога, name — валидная C-строка.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd только что успешно открыт.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn open_dir_at(dir: &File, name: &OsStr, display: &Path) -> Result<File, OpenError> {
    openat(dir, name, libc::O_RDONLY | libc::O_DIRECTORY)
        .map_err(|error| map_open_error(&error, display))
}

fn open_file_at(dir: &File, name: &OsStr, display: &Path) -> Result<File, OpenError> {
    openat(dir, name, libc::O_RDONLY).map_err(|error| map_open_error(&error, display))
}

fn map_open_error(error: &io::Error, display: &Path) -> OpenError {
    if error.raw_os_error() == Some(libc::ELOOP) {
        return OpenError::Insecure(symlink_message(display));
    }
    // На Linux openat(O_NOFOLLOW|O_DIRECTORY) на символической ссылке отдаёт ENOTDIR;
    // к этому моменту fstatat её уже отсеивает, но гонку тоже считаем ссылкой.
    if error.raw_os_error() == Some(libc::ENOTDIR) {
        return OpenError::Insecure(format!(
            "путь {} содержит символическую ссылку или не является каталогом; root-демон не ходит по ссылкам",
            display.display()
        ));
    }
    OpenError::Io(io::Error::new(error.kind(), error.to_string()))
}

/// root-демон не должен читать файл, который может изменить кто-то ещё, и не должен
/// раскрывать секреты группе или остальным.
pub(crate) fn private_file_problem(path: &Path, mode: u32) -> Option<String> {
    (mode & 0o077 != 0).then(|| {
        format!(
            "файл доступен группе или всем (права {:03o}); нужны права 0600: chmod 600 {}",
            mode & 0o777,
            path.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("raycat-secure-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    #[test]
    fn root_open_rejects_group_read_write_and_symlinks() {
        let dir = scratch("mode");
        let path = dir.join("file");
        fs::write(&path, "x").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(open_checked(&path, true).is_ok());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        assert!(matches!(
            open_checked(&path, true),
            Err(OpenError::Insecure(_))
        ));
        assert!(private_file_problem(&path, 0o640).is_some());
        assert!(private_file_problem(&path, 0o600).is_none());

        let target = dir.join("target");
        fs::write(&target, "x").unwrap();
        let link = dir.join("link");
        symlink(&target, &link).unwrap();
        assert!(matches!(
            open_checked(&link, true),
            Err(OpenError::Insecure(_))
        ));
        // Пользовательский режим не ужесточаем: симлинк для себя разрешён.
        assert!(open_checked(&link, false).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn root_open_rejects_writable_parent_directory() {
        let dir = scratch("parent");
        let path = dir.join("file");
        fs::write(&path, "x").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(matches!(
            open_checked(&path, true),
            Err(OpenError::Insecure(_))
        ));
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(open_checked(&path, true).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }
}
