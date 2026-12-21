//! Безопасное открытие файлов настроек и секретов от root: без перехода по
//! символическим ссылкам, с проверкой прав каталогов и владельца/physical mode.

use std::ffi::{CString, OsStr, OsString};
use std::fs::{File, Metadata};
use std::io::{self, Read as _};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt};
use std::path::{Component, Path, PathBuf};

#[derive(Debug)]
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
        // O_NONBLOCK не даёт открытию FIFO или устройства заблокировать процесс до проверки.
        let file = File::options()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .map_err(OpenError::Io)?;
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

/// Каталог, в котором root-запись создаёт временный файл, и имя заменяемого файла.
/// Все операции с файлом идут относительно дескриптора каталога, а не по пути.
pub(crate) struct RootParent {
    pub(crate) dir: File,
    pub(crate) name: OsString,
    pub(crate) display: PathBuf,
}

/// Открывает родительский каталог для записи от root: без перехода по символическим
/// ссылкам в любом компоненте пути и без записи в каталоги, доступные группе или всем.
pub(crate) fn open_parent_root(path: &Path) -> Result<RootParent, OpenError> {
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
    let Some((last, parents)) = components.split_last() else {
        return Err(OpenError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} не является обычным файлом", path.display()),
        )));
    };
    for component in parents {
        match component {
            Component::Normal(name) => {
                display.push(name);
                if is_symlink(&dir, name).map_err(OpenError::Io)? {
                    return Err(OpenError::Insecure(symlink_message(&display)));
                }
                let next = open_dir_at(&dir, name, &display)?;
                check_dir_mode(&display, &next.metadata().map_err(OpenError::Io)?)?;
                dir = next;
            }
            Component::ParentDir => {
                display.push("..");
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
    let Component::Normal(name) = last else {
        return Err(OpenError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} не является обычным файлом", path.display()),
        )));
    };
    display.push(name);
    Ok(RootParent {
        dir,
        name: name.to_os_string(),
        display,
    })
}

/// Метаданные заменяемого файла без перехода по конечной символической ссылке.
/// Ссылка и не-файл отклоняются: root-демон пишет только в обычный файл.
pub(crate) fn target_metadata(
    dir: &File,
    name: &OsStr,
    display: &Path,
) -> Result<Metadata, OpenError> {
    let file = openat(dir, name, libc::O_PATH).map_err(|error| {
        if error.raw_os_error() == Some(libc::ELOOP) {
            OpenError::Insecure(symlink_message(display))
        } else {
            OpenError::Io(error)
        }
    })?;
    let meta = file.metadata().map_err(OpenError::Io)?;
    if meta.file_type().is_symlink() {
        return Err(OpenError::Insecure(symlink_message(display)));
    }
    if !meta.is_file() {
        return Err(OpenError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} не является обычным файлом", display.display()),
        )));
    }
    Ok(meta)
}

/// Читает файл не больше `limit` байт. Для root действуют те же проверки, что у
/// файла настроек: без символических ссылок в пути, каталоги не доступны на запись
/// группе или остальным, файл 0600. Обычный пользователь читает как раньше.
pub fn read_private(path: &Path, root: bool, limit: u64) -> Result<Vec<u8>, String> {
    let fail = |error: io::Error| format!("не удалось прочитать {}: {error}", path.display());
    let (file, metadata) = match open_checked(path, root) {
        Ok(opened) => opened,
        Err(OpenError::Io(error)) => return Err(fail(error)),
        Err(OpenError::Insecure(message)) => {
            return Err(format!(
                "не удалось прочитать {}: {message}",
                path.display()
            ));
        }
    };
    if !metadata.is_file() {
        return Err(format!(
            "не удалось прочитать {}: не является обычным файлом",
            path.display()
        ));
    }
    if root && let Some(message) = private_file_problem(path, metadata.permissions().mode()) {
        return Err(format!(
            "не удалось прочитать {}: {message}",
            path.display()
        ));
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(fail)?;
    if u64::try_from(bytes.len()).is_ok_and(|len| len > limit) {
        return Err(format!("файл {} длиннее {limit} байт", path.display()));
    }
    Ok(bytes)
}

/// Создаёт отсутствующие родительские каталоги для root-записи, не переходя по
/// символическим ссылкам; существующие каталоги проверяются на права.
pub(crate) fn create_parent_dirs_root(path: &Path) -> Result<(), OpenError> {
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
    let Some((_, parents)) = components.split_last() else {
        return Ok(());
    };
    for component in parents {
        match component {
            Component::Normal(name) => {
                display.push(name);
                match is_symlink(&dir, name) {
                    Ok(true) => return Err(OpenError::Insecure(symlink_message(&display))),
                    Ok(false) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        match mkdir_at(&dir, name) {
                            Ok(()) => {}
                            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                            Err(error) => return Err(OpenError::Io(error)),
                        }
                    }
                    Err(error) => return Err(OpenError::Io(error)),
                }
                let next = open_dir_at(&dir, name, &display)?;
                check_dir_mode(&display, &next.metadata().map_err(OpenError::Io)?)?;
                dir = next;
            }
            Component::ParentDir => {
                display.push("..");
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
    Ok(())
}

#[allow(unsafe_code)]
fn mkdir_at(dir: &File, name: &OsStr) -> io::Result<()> {
    let name = CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "имя содержит NUL"))?;
    let mode: libc::mode_t = 0o700;
    // SAFETY: dir — живой дескриптор каталога, name — валидная NUL-терминированная строка;
    // mode передаётся для mkdirat.
    let result = unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), mode) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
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
            "каталог {} доступен на запись группе или всем (права {:03o}); root-демон не читает и не пишет файлы из такого каталога",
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

/// Создаёт новый приватный файл в каталоге по его дескриптору: `O_EXCL` не даёт
/// открыть существующий файл или ссылку, `O_NOFOLLOW` — уйти по ссылке, `0600` сразу
/// закрывает чтение группе и остальным.
#[allow(unsafe_code)]
pub(crate) fn create_private_at(dir: &File, name: &OsStr) -> io::Result<File> {
    let name = CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "имя содержит NUL"))?;
    let mode: libc::mode_t = 0o600;
    // SAFETY: dir — живой дескриптор каталога, name — валидная C-строка; mode передаётся
    // для O_CREAT.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            mode,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd только что успешно открыт и принадлежит нам.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Удаляет элемент каталога по дескриптору, не переходя по символической ссылке.
#[allow(unsafe_code)]
pub(crate) fn unlink_at(dir: &File, name: &OsStr) -> io::Result<()> {
    let name = CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "имя содержит NUL"))?;
    // SAFETY: dir — живой дескриптор каталога, name — валидная C-строка; flags = 0.
    let result = unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn open_dir_at(dir: &File, name: &OsStr, display: &Path) -> Result<File, OpenError> {
    openat(dir, name, libc::O_RDONLY | libc::O_DIRECTORY)
        .map_err(|error| map_open_error(&error, display))
}

fn open_file_at(dir: &File, name: &OsStr, display: &Path) -> Result<File, OpenError> {
    // O_NONBLOCK: FIFO и устройства открываются сразу и затем отклоняются проверкой типа.
    openat(dir, name, libc::O_RDONLY | libc::O_NONBLOCK)
        .map_err(|error| map_open_error(&error, display))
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
    fn root_parent_traversal_rejects_links_bad_dirs_and_non_files() {
        let dir = scratch("parent-write");
        let file = dir.join("config.toml");
        fs::write(&file, "x").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        let parent = open_parent_root(&file).unwrap();
        assert_eq!(parent.name, "config.toml");
        let meta = target_metadata(&parent.dir, &parent.name, &parent.display).unwrap();
        assert!(meta.is_file());
        assert!(matches!(
            target_metadata(&parent.dir, OsStr::new("missing"), &parent.display),
            Err(OpenError::Io(_))
        ));

        let sub = dir.join("sub");
        fs::create_dir(&sub).unwrap();
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o700)).unwrap();
        let via_parent = dir.join("sub").join("..").join("config.toml");
        let parent = open_parent_root(&via_parent).unwrap();
        assert_eq!(parent.name, "config.toml");
        assert!(target_metadata(&parent.dir, &parent.name, &parent.display).is_ok());

        let target = dir.join("target");
        fs::write(&target, "x").unwrap();
        let link = dir.join("link");
        symlink(&target, &link).unwrap();
        assert!(matches!(
            open_parent_root(&dir.join("link").join("x")),
            Err(OpenError::Insecure(_))
        ));
        let parent = open_parent_root(&file).unwrap();
        assert!(matches!(
            target_metadata(&parent.dir, OsStr::new("link"), &parent.display),
            Err(OpenError::Insecure(_))
        ));

        let nested = dir.join("nested");
        fs::create_dir(&nested).unwrap();
        let parent = open_parent_root(&nested).unwrap();
        assert!(matches!(
            target_metadata(&parent.dir, &parent.name, &parent.display),
            Err(OpenError::Io(_))
        ));
        assert!(open_parent_root(Path::new("/")).is_err());

        let open = dir.join("open");
        fs::create_dir(&open).unwrap();
        fs::set_permissions(&open, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(matches!(
            open_parent_root(&open.join("config.toml")),
            Err(OpenError::Insecure(_))
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn private_files_are_created_and_removed_by_dir_fd() {
        let dir = scratch("create");
        let dir_file = File::open(&dir).unwrap();
        let name = OsStr::new("new");
        let file = create_private_at(&dir_file, name).unwrap();
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        drop(file);
        assert_eq!(
            create_private_at(&dir_file, name).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        unlink_at(&dir_file, name).unwrap();
        assert!(!dir.join("new").exists());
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

    #[test]
    fn root_private_read_rejects_links_modes_and_oversize() {
        let dir = scratch("read-private");
        let path = dir.join("file");
        fs::write(&path, "secret").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read_private(&path, true, 100).unwrap(), b"secret");
        assert!(
            read_private(&path, true, 3)
                .unwrap_err()
                .contains("длиннее")
        );

        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_private(&path, true, 100).unwrap_err().contains("0600"));
        assert_eq!(read_private(&path, false, 100).unwrap(), b"secret");

        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.join("link");
        symlink(&path, &link).unwrap();
        assert!(
            read_private(&link, true, 100)
                .unwrap_err()
                .contains("ссылк")
        );
        assert_eq!(read_private(&link, false, 100).unwrap(), b"secret");

        let dangling = dir.join("dangling");
        symlink(dir.join("missing"), &dangling).unwrap();
        assert!(
            read_private(&dangling, true, 100)
                .unwrap_err()
                .contains("ссылк")
        );
        assert!(read_private(&dangling, false, 100).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn root_parent_dirs_are_created_privately_without_following_links() {
        let dir = scratch("mkdir");
        let nested = dir.join("a").join("b");
        create_parent_dirs_root(&nested.join("file")).unwrap();
        assert_eq!(
            fs::metadata(&nested).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(dir.join("a")).unwrap().permissions().mode() & 0o777,
            0o700
        );

        let linked = dir.join("linked");
        symlink(dir.join("elsewhere"), &linked).unwrap();
        assert!(matches!(
            create_parent_dirs_root(&linked.join("sub").join("file")),
            Err(OpenError::Insecure(_))
        ));
        assert!(!dir.join("elsewhere").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[allow(unsafe_code)]
    fn make_fifo(path: &Path) {
        let name = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `name` — валидная NUL-терминированная строка; mkfifo создаёт файл по пути.
        let result = unsafe { libc::mkfifo(name.as_ptr(), 0o600) };
        assert_eq!(result, 0, "mkfifo: {}", io::Error::last_os_error());
    }

    #[test]
    fn a_fifo_is_opened_nonblocking_and_rejected_as_not_regular() {
        let dir = scratch("fifo");
        let path = dir.join("pipe");
        make_fifo(&path);

        let (_, meta) = open_checked(&path, false).unwrap();
        assert!(!meta.is_file());
        let error = read_private(&path, true, 100).unwrap_err();
        assert!(error.contains("не является обычным файлом"), "{error}");
        let error = read_private(&path, false, 100).unwrap_err();
        assert!(error.contains("не является обычным файлом"), "{error}");
        let _ = fs::remove_dir_all(&dir);
    }
}
